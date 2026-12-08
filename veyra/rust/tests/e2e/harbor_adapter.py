"""integrations/harbor/soro_harbor_agent.py end to end, without Harbor installed: a Harbor-shaped
environment (async exec / upload_file / download_file) backed by a real Docker container, and a
scripted model. Exercises the exec bridge (argv -> environment.exec, stdin via upload, binary stdout
via download), setup() workdir detection, the gate, the sandboxed verifier and rollback through tar.
  python tests/e2e/harbor_adapter.py <abs path to soro binary> [--image python:3.12-slim]
"""
import argparse, asyncio, json, pathlib, subprocess, sys, tempfile, threading, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ap = argparse.ArgumentParser()
ap.add_argument("soro")
ap.add_argument("--image", default="python:3.12-slim")
A = ap.parse_args()
ROOT = pathlib.Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "integrations" / "harbor"))
from soro_harbor_agent import SoroAgent  # noqa: E402

ok = True
CTR = f"soro-harbor-{uuid.uuid4().hex[:8]}"


def check(c, what):
    global ok
    ok &= bool(c)
    print(("PASS " if c else "FAIL ") + what, flush=True)


def sh(cmd, i):
    return {"id": f"c{i}", "type": "function", "function": {"name": "shell", "arguments": json.dumps({"command": cmd})}}


FIX = "printf 'def add(a, b):\\n    return a + b\\n' > calc.py"


class Model(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        b = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        msgs = b["messages"]
        sysm, task = msgs[0]["content"], msgs[1]["content"]
        n = sum(1 for m in msgs if m["role"] == "tool")
        users = [m["content"] for m in msgs if m["role"] == "user"]
        msg = {"role": "assistant", "content": ""}
        if "independent verifier" in sysm:
            if n == 0:
                msg["tool_calls"] = [sh("rm -f calc.py; echo gone", 0)]
            else:
                msg["content"] = "VERDICT: PASS"
        elif "ROLLBACK" in task:
            if any("soro rollback" in u for u in users):
                msg["content"] = "reverted"
            elif n == 0:
                msg["tool_calls"] = [sh("echo 'garbage(' > calc.py", 1)]
            else:
                msg["tool_calls"] = [sh("python3 test_calc.py", 1 + n)]
        else:
            gate = [i for i, m in enumerate(msgs) if m["role"] == "user" and "verification gate" in m["content"]]
            if not gate:
                if n == 0:
                    msg["tool_calls"] = [sh("seq 1 500", 0)]     # long output -> digest
                else:
                    msg["content"] = "done"
            else:
                k = sum(1 for m in msgs[gate[0]:] if m["role"] == "tool")
                msg["tool_calls"] = [sh(FIX, 10)] if k == 0 else ([sh("python3 test_calc.py", 11)] if k == 1 else None)
                if k >= 2:
                    msg.pop("tool_calls")
                    msg["content"] = "fixed"
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 30, "completion_tokens": 7}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


srv = ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=srv.serve_forever, daemon=True).start()


class ExecResult:
    def __init__(self, stdout, stderr, return_code):
        self.stdout, self.stderr, self.return_code = stdout, stderr, return_code


class DockerEnv:
    """Harbor-shaped environment over `docker exec` / `docker cp` (what Harbor's Docker env does)."""

    def __init__(self, ctr, workdir):
        self.ctr, self.workdir, self.execs = ctr, workdir, 0

    async def exec(self, command, cwd=None, env=None, timeout_sec=None, user=None):
        self.execs += 1
        p = await asyncio.create_subprocess_exec("docker", "exec", "-w", cwd or self.workdir, self.ctr, "bash", "-lc", command,
                                                 stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        out, err = await asyncio.wait_for(p.communicate(), timeout=timeout_sec)
        return ExecResult(out.decode("utf-8", "replace"), err.decode("utf-8", "replace"), p.returncode)

    async def upload_file(self, source_path, target_path):
        p = await asyncio.create_subprocess_exec("docker", "cp", str(source_path), f"{self.ctr}:{target_path}")
        await p.wait()

    async def download_file(self, source_path, target_path):
        p = await asyncio.create_subprocess_exec("docker", "cp", f"{self.ctr}:{source_path}", str(target_path),
                                                 stdout=asyncio.subprocess.DEVNULL, stderr=asyncio.subprocess.DEVNULL)
        await p.wait()


class Ctx:
    n_input_tokens = n_output_tokens = metadata = None


def docker(*a, input=None):
    return subprocess.run(["docker", *a], capture_output=True, text=True, input=input)


def put(path, text):
    docker("exec", "-i", CTR, "sh", "-c", f"mkdir -p $(dirname {path}) && cat > {path}", input=text)


async def trial(workdir, instruction, extra=""):
    for k, v in {"calc.py": "def add(a, b):\n    return a - b\n",
                 "test_calc.py": "from calc import add\nassert add(2, 3) == 5\nprint('ALL OK')\n"}.items():
        put(f"{workdir}/{k}", v)
    env = DockerEnv(CTR, workdir)
    logs = pathlib.Path(tempfile.mkdtemp(prefix="soro-harbor-logs-"))
    agent = SoroAgent(logs_dir=logs, model_name="scripted", soro_bin=A.soro,
                      base_url=f"http://127.0.0.1:{srv.server_address[1]}/v1", max_steps=30, max_wall_s=300, cmd_timeout_s=60,
                      extra_toml=extra)
    await agent.setup(env)
    ctx = Ctx()
    await agent.run(instruction, env, ctx)
    return agent, env, ctx, logs


if docker("info").returncode != 0:
    sys.exit("Docker daemon is not running")
st = docker("run", "-d", "--rm", "-w", "/app", "--name", CTR, A.image, "sleep", "3600")
if st.returncode:
    sys.exit(st.stderr)
try:
    agent, env, ctx, logs = asyncio.run(trial("/app", "Fix calc.py so that `python3 test_calc.py` passes."))
    rep = json.loads((logs / "soro_report.json").read_text())
    check(agent.workdir == "/app", f"setup() detects the task workdir ({agent.workdir})")
    check(rep["outcome"]["status"] == "done" and [v["passed"] for v in rep["verifications"]] == [False, True],
          f"soro ran through the bridge: gate blocked, then passed ({rep['outcome']['status']})")
    check(docker("exec", CTR, "cat", "/app/calc.py").stdout.strip().endswith("return a + b"),
          "fix is in the task container; verifier's rm undone via tar through upload/download")
    events = [json.loads(l) for l in open(logs / "soro_run.jsonl", encoding="utf-8")]
    digests = [e for e in events if e["event"] == "msg" and "stored as observation" in str(e["message"].get("content"))]
    check(digests, "500-line output came back through the bridge and was digested")
    check(ctx.n_input_tokens and ctx.n_output_tokens and ctx.metadata["bridge_calls"] > 5,
          f"AgentContext filled (tokens {ctx.n_input_tokens}/{ctx.n_output_tokens}, bridge calls {ctx.metadata['bridge_calls']})")
    check(docker("exec", CTR, "sh", "-c", "ls /tmp/.soro_* 2>/dev/null | wc -l").stdout.strip() == "0", "bridge temp files cleaned up")

    agent, env, ctx, logs = asyncio.run(trial("/work", "ROLLBACK keep `python3 test_calc.py` unchanged."))
    rep = json.loads((logs / "soro_report.json").read_text())
    events = [json.loads(l) for l in open(logs / "soro_run.jsonl", encoding="utf-8")]
    check(any(e["event"] == "rollback" for e in events) and docker("exec", CTR, "cat", "/work/calc.py").stdout == "def add(a, b):\n    return a - b\n",
          "rollback restored the file in the task container (tar stdin via upload_file)")
finally:
    docker("rm", "-f", CTR)

print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
