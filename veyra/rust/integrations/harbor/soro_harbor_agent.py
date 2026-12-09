"""Harbor agent that runs `soro run --terminal` against a Harbor task environment (Terminal-Bench 2.0).

soro runs on the host. Every command it issues (shell commands, snapshots, tar checkpoints, the
environment probe, verification) goes into the task environment through a local exec bridge that
calls `environment.exec`, so it works with any Harbor environment (local Docker, Daytona, ...).
Binary data (checkpoint archives) moves through upload_file/download_file, not exec stdout.

  harbor run --dataset terminal-bench@2.0 -n 4 \
      -a integrations.harbor.soro_harbor_agent:SoroAgent -m <model> \
      --ak soro_bin=/abs/path/soro --ak endpoint=https://api.example.com/v1 --ak api_key_env=MY_KEY

Agent kwargs (--ak key=value): soro_bin (default "soro" on PATH), endpoint (the model's OpenAI-compatible
URL; `base_url` is reserved by Harbor), api_key_env, model (else
-m), max_steps (80), max_wall_s (1800), max_tokens (3000000), cmd_timeout_s (180), verify_llm (true),
extra_toml (raw TOML appended to the generated soro.toml), terminal_<key>=<toml value> (sets
[run.terminal].<key>, e.g. --ak terminal_keep_outputs=5), install_tmux (true).
"""
import asyncio, base64, json, os, pathlib, shlex, struct, sys, tempfile, uuid

try:
    from harbor.agents.base import BaseAgent  # type: ignore
except ImportError:  # lets the adapter be tested without Harbor installed
    class BaseAgent:  # type: ignore
        def __init__(self, logs_dir=None, model_name=None, logger=None, **kwargs):
            self.logs_dir = pathlib.Path(logs_dir or tempfile.mkdtemp())
            self.model_name = model_name
            self.logger = logger

HERE = pathlib.Path(__file__).resolve().parent
CLIENT = HERE / "bridge_client.py"


def _toml_str(v):
    return json.dumps(str(v))


class ExecBridge:
    """Local TCP server that runs bridge_client requests through `environment.exec`."""

    def __init__(self, environment):
        self.env = environment
        self.server = None
        self.port = None
        self.calls = 0

    async def start(self):
        self.server = await asyncio.start_server(self._handle, "127.0.0.1", 0)
        self.port = self.server.sockets[0].getsockname()[1]

    async def stop(self):
        if self.server:
            self.server.close()
            await self.server.wait_closed()

    async def _handle(self, reader, writer):
        try:
            n = struct.unpack(">I", await reader.readexactly(4))[0]
            req = json.loads(await reader.readexactly(n))
            data = await reader.readexactly(req["stdin"]) if req["stdin"] else b""
            code, out, err = await self.run(req["command"], data, req.get("timeout", 900))
        except Exception as e:  # report bridge failures as a failed command, never hang soro
            code, out, err = 125, b"", f"soro harbor bridge error: {e!r}".encode()
        header = json.dumps({"code": code, "stdout": len(out), "stderr": len(err)}).encode()
        writer.write(struct.pack(">I", len(header)) + header + out + err)
        await writer.drain()
        writer.close()

    async def run(self, command, stdin_bytes, timeout):
        self.calls += 1
        tag = uuid.uuid4().hex[:12]
        rin, rout, rerr = f"/tmp/.soro_in_{tag}", f"/tmp/.soro_out_{tag}", f"/tmp/.soro_err_{tag}"
        tmp = pathlib.Path(tempfile.mkdtemp(prefix="soro-bridge-"))
        try:
            redirect_in = "< /dev/null"
            if stdin_bytes:
                (tmp / "in").write_bytes(stdin_bytes)
                await self.env.upload_file(str(tmp / "in"), rin)
                redirect_in = f"< {rin}"
            # One round trip: run, then return stdout/stderr base64-encoded (binary-safe) in the same
            # exec and clean up. Images without base64 fall back to download_file.
            wrapped = (
                f"sh -c {shlex.quote(command)} {redirect_in} > {rout} 2> {rerr}; rc=$?; "
                f"if command -v base64 >/dev/null 2>&1; then echo __SORO_B64; base64 {rout} | tr -d '\\n'; echo; "
                f"base64 {rerr} | tr -d '\\n'; echo; rm -f {rin} {rout} {rerr}; fi; echo \"__SORO_RC=$rc\""
            )
            try:
                res = await self.env.exec(wrapped, timeout_sec=timeout)
            except Exception as e:  # timeout or environment error
                await self._cleanup(rin, rout, rerr)
                return None, b"", f"soro: command failed in the environment: {e!r}".encode()
            lines = (res.stdout or "").splitlines()
            rc_line = [l for l in lines if l.startswith("__SORO_RC=")]
            code = int(rc_line[-1].split("=", 1)[1]) if rc_line else (res.return_code or 1)
            if "__SORO_B64" in lines:
                i = len(lines) - 1 - lines[::-1].index("__SORO_B64")
                out = base64.b64decode(lines[i + 1]) if i + 1 < len(lines) else b""
                err = base64.b64decode(lines[i + 2]) if i + 2 < len(lines) else b""
                return code, out, err
            await self.env.download_file(rout, str(tmp / "out"))
            await self.env.download_file(rerr, str(tmp / "err"))
            out = (tmp / "out").read_bytes() if (tmp / "out").exists() else b""
            err = (tmp / "err").read_bytes() if (tmp / "err").exists() else b""
            await self._cleanup(rin, rout, rerr)
            return code, out, err
        finally:
            for p in tmp.iterdir():
                p.unlink()
            tmp.rmdir()

    async def _cleanup(self, *paths):
        try:
            await self.env.exec("rm -f " + " ".join(paths), timeout_sec=30)
        except Exception:
            pass


class SoroAgent(BaseAgent):
    def __init__(self, logs_dir=None, model_name=None, logger=None, **kwargs):
        super().__init__(logs_dir=logs_dir, model_name=model_name, logger=logger)
        self.kw = {k: v for k, v in kwargs.items() if v is not None}
        self.workdir = None

    @staticmethod
    def name() -> str:
        return "soro"

    def version(self):
        return "0.4-dev"

    async def setup(self, environment) -> None:
        res = await environment.exec("pwd", timeout_sec=60)
        self.workdir = (res.stdout or "/").strip().splitlines()[-1] if res.stdout else "/"
        # soro's `tmux` tool (interactive programs) needs tmux in the task environment; install it
        # best-effort the way terminus-2 does. Without it the tool says so and shell still works.
        if str(self.kw.get("install_tmux", "true")).lower() == "true":
            await environment.exec(
                "command -v tmux >/dev/null 2>&1 || (command -v apt-get >/dev/null 2>&1 && "
                "(apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq tmux) || "
                "(command -v apk >/dev/null 2>&1 && apk add --no-cache tmux) || "
                "(command -v dnf >/dev/null 2>&1 && dnf install -y -q tmux) || true) >/dev/null 2>&1",
                timeout_sec=300)

    def _toml(self, host_dir, port):
        k = self.kw
        model = k.get("model") or self.model_name or "model"
        key_env = k.get("api_key_env")
        prefix = [sys.executable, str(CLIENT), str(port)]
        return f'''[trace]
path = {_toml_str(host_dir / "trace.jsonl")}
wal = {_toml_str(host_dir / "wal.jsonl")}
[run]
max_steps = {int(k.get("max_steps", 80))}
max_wall_s = {int(k.get("max_wall_s", 1800))}
max_tokens = {int(k.get("max_tokens", 3000000))}
max_retries = 6
[run.terminal]
workdir = {_toml_str(host_dir / "state")}
exec_prefix = {json.dumps(prefix)}
container_root = {_toml_str(self.workdir or "/")}
cmd_timeout_s = {int(k.get("cmd_timeout_s", 180))}
verify_llm = {str(k.get("verify_llm", "true")).lower()}
{"".join(f"{key[len('terminal_'):]} = {val}" + chr(10) for key, val in k.items() if key.startswith("terminal_"))}
[run.model]
base_url = {_toml_str(k.get("endpoint") or k.get("base_url") or "http://127.0.0.1:1234/v1")}
model = {_toml_str(model)}
{f"api_key_env = {_toml_str(key_env)}" if key_env else ""}
timeout_s = 600
{k.get("extra_toml", "")}
'''

    async def run(self, instruction: str, environment, context) -> None:
        if self.workdir is None:
            await self.setup(environment)
        host = pathlib.Path(tempfile.mkdtemp(prefix="soro-harbor-"))
        (host / "state").mkdir()
        bridge = ExecBridge(environment)
        await bridge.start()
        try:
            (host / "soro.toml").write_text(self._toml(host, bridge.port), encoding="utf-8")
            soro = self.kw.get("soro_bin", "soro")
            env = {**os.environ, "SORO_BRIDGE_TIMEOUT": str(int(self.kw.get("cmd_timeout_s", 180)) + 60)}
            proc = await asyncio.create_subprocess_exec(
                soro, "-c", str(host / "soro.toml"), "run", "--terminal", instruction, "--json", "--yes-for", "shell",
                stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE, env=env)
            out, err = await proc.communicate()
        finally:
            await bridge.stop()
        logs = pathlib.Path(self.logs_dir)
        logs.mkdir(parents=True, exist_ok=True)
        (logs / "soro_stderr.txt").write_bytes(err)
        try:
            rep = json.loads(out.decode("utf-8", "replace"))
        except json.JSONDecodeError:
            rep = {"outcome": {"status": "error", "detail": err.decode("utf-8", "replace")[-2000:]}}
        (logs / "soro_report.json").write_text(json.dumps(rep, indent=1), encoding="utf-8")
        if rep.get("log") and pathlib.Path(rep["log"]).exists():
            (logs / "soro_run.jsonl").write_bytes(pathlib.Path(rep["log"]).read_bytes())
        if context is not None:
            context.n_input_tokens = rep.get("prompt_tokens")
            context.n_output_tokens = rep.get("completion_tokens")
            context.metadata = {
                "soro_outcome": rep.get("outcome"), "steps": rep.get("steps"), "tool_calls": rep.get("tool_calls"),
                "verifications": rep.get("verifications"), "bridge_calls": bridge.calls,
            }
