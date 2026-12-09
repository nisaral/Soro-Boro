"""`soro run --terminal` against a REAL Docker container (scripted model, no LLM, light load).
Needs a running Docker daemon; pulls python:3.12-slim (~50 MB) on first use.
  python tests/e2e/terminal_docker.py <abs path to soro binary> [--image python:3.12-slim]

Covers: commands run inside the container (cd to container_root), fingerprint probed there,
snapshots via find, checkpoints via tar out/in, verifier sandbox restore, rollback, file checks.
"""
import argparse, json, pathlib, subprocess, sys, tempfile, threading, uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ap = argparse.ArgumentParser()
ap.add_argument("soro")
ap.add_argument("--image", default="python:3.12-slim")
A = ap.parse_args()
ok = True
CTR = f"soro-e2e-{uuid.uuid4().hex[:8]}"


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
        tools = [m for m in msgs if m["role"] == "tool"]
        users = [m["content"] for m in msgs if m["role"] == "user"]
        n = len(tools)
        msg = {"role": "assistant", "content": ""}
        if "independent verifier" in sysm:
            msg["tool_calls"] = [sh("rm -f calc.py && echo removed", 0)] if n == 0 else None
            if n:
                msg.pop("tool_calls")
                msg["content"] = "VERDICT: PASS"
        elif "BUILDFIX" in task:
            gate = [i for i, m in enumerate(msgs) if m["role"] == "user" and "verification gate" in m["content"]]
            if not gate:
                msg["content"] = "done" if n else None
                if not n:
                    msg["tool_calls"] = [sh("uname -a && python3 --version", 0)]
                    msg["content"] = ""
            else:
                k = sum(1 for m in msgs[gate[0]:] if m["role"] == "tool")
                if k == 0:
                    msg["tool_calls"] = [sh(FIX, 10)]
                elif k == 1:
                    msg["tool_calls"] = [sh("python3 test_calc.py", 11)]
                else:
                    msg["content"] = "fixed"
        elif "SESSION" in task:
            steps = [("shell", {"command": "mkdir -p /srv/site && cd /srv/site && echo hello-from-server > index.html && export GREETING=hi42"}),
                     ("shell", {"command": "pwd; echo greeting=$GREETING"}),
                     ("shell", {"command": "python3 -m http.server 8765 &"}),
                     ("shell", {"command": "sleep 1; python3 -c 'import urllib.request; print(urllib.request.urlopen(\"http://127.0.0.1:8765/index.html\").read().decode())'"}),
                     ("tmux", {"keys": "python3", "wait_s": 1.5}),
                     ("tmux", {"keys": "print(6*7)", "wait_s": 1.0}),
                     ("tmux", {"key": "C-d", "wait_s": 0.5})]
            if n < len(steps):
                name, args = steps[n]
                msg["tool_calls"] = [{"id": f"s{n}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}]
            else:
                msg["content"] = "session checks done"
        elif "ROLLBACK" in task:
            if any("soro rollback" in u for u in users):
                msg["content"] = "reverted"
            elif n == 0:
                msg["tool_calls"] = [sh("echo 'garbage(' > calc.py", 20)]
            else:
                msg["tool_calls"] = [sh("python3 test_calc.py", 20 + n)]
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


srv = ThreadingHTTPServer(("0.0.0.0", 0), Model)
threading.Thread(target=srv.serve_forever, daemon=True).start()


def docker(*args, input=None):
    return subprocess.run(["docker", *args], capture_output=True, text=True, input=input)


def cat(path):
    return docker("exec", CTR, "cat", path).stdout


def setup(root, term=""):
    docker("exec", CTR, "sh", "-c", f"rm -rf {root} && mkdir -p {root}")
    files = {"calc.py": "def add(a, b):\n    return a - b\n",
             "test_calc.py": "from calc import add\nassert add(2, 3) == 5, 'add is wrong'\nprint('ALL OK')\n"}
    for k, v in files.items():
        docker("exec", "-i", CTR, "sh", "-c", f"cat > {root}/{k}", input=v)
    d = pathlib.Path(tempfile.mkdtemp(prefix="soro-docker-"))
    (d / "host").mkdir()
    (d / "soro.toml").write_text(f'''[trace]
path = {json.dumps(str(d / "trace.jsonl"))}
wal = {json.dumps(str(d / "wal.jsonl"))}
[run]
max_steps = 30
max_wall_s = 300
[run.terminal]
workdir = {json.dumps(str(d / "host"))}
exec_prefix = ["docker", "exec", "-i", "{CTR}"]
container_root = "{root}"
cmd_timeout_s = 60
{term}
[run.model]
base_url = "http://127.0.0.1:{srv.server_address[1]}/v1"
model = "scripted"
''')
    return d


def run(d, task):
    p = subprocess.run([A.soro, "-c", str(d / "soro.toml"), "run", "--terminal", task, "--json", "--yes-for", "shell"],
                       capture_output=True, text=True, encoding="utf-8", timeout=600, stdin=subprocess.DEVNULL)
    if not p.stdout.strip():
        print(p.stderr[-2000:])
    r = json.loads(p.stdout)
    r["events"] = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
    return r


if docker("info").returncode != 0:
    sys.exit("Docker daemon is not running")
st = docker("run", "-d", "--rm", "--name", CTR, A.image, "sleep", "3600")
if st.returncode:
    sys.exit(st.stderr)
try:
    d = setup("/app")
    r = run(d, "BUILDFIX Fix calc.py so that `python3 test_calc.py` passes.")
    fp = json.dumps([e for e in r["events"] if e["event"] == "msg" and e["message"]["role"] == "user"][0])
    check("cwd: /app" in fp and "python3" in fp and "calc.py" in fp, "fingerprint probed inside the container")
    check([v["passed"] for v in r["verifications"]] == [False, True], f"gate blocked then passed ({[v['passed'] for v in r['verifications']]})")
    check(cat("/app/calc.py").strip().endswith("return a + b"), "fix landed in the container; verifier's rm was undone")
    check(any(e["event"] == "checkpoint" for e in r["events"]), "checkpoints taken via tar")

    # persistent session: cd/export carry over, background server keeps running, tmux drives a REPL
    docker("exec", CTR, "sh", "-c", "apt-get update -qq >/dev/null 2>&1 && apt-get install -y -qq tmux >/dev/null 2>&1")
    d = setup("/app3", "verify = false")
    r = run(d, "SESSION check the session")
    outs = [e["message"]["content"] for e in r["events"] if e["event"] == "msg" and e["message"]["role"] == "tool"]
    check("/srv/site" in outs[1] and "greeting=hi42" in outs[1], "session: cd and export persist to the next command")
    check("started in background" in outs[2] and "hello-from-server" in outs[3], "session: background server keeps running and answers")
    check("42" in outs[5] and ">>>" in outs[5], f"tmux: python REPL driven interactively ({outs[5][-120:]!r})")

    d = setup("/app2", "check_fail_limit = 3\nverify_llm = false")
    r = run(d, "ROLLBACK keep `python3 test_calc.py` as it was.")
    check(any(e["event"] == "rollback" for e in r["events"]) and cat("/app2/calc.py") == "def add(a, b):\n    return a - b\n",
          "rollback restored the file inside the container")
finally:
    docker("rm", "-f", CTR)

print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
