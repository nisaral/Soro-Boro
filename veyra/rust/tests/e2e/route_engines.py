"""`soro route` end to end: the 5 SoroBench servers replayed live behind soro, every engine, and the gate.
LLM and Kev endpoints are local fakes (no real API calls).
  python tests/e2e/route_engines.py <abs path to soro binary>
"""
import json, os, pathlib, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer as HTTPServer
SORO, HERE = sys.argv[1], pathlib.Path(__file__).parent.resolve()
FIX = HERE.parent / "fixtures" / "tool_lists"
servers = {"fs": "raw_tools_list_filesystem", "memory": "raw_tools_list_memory", "git": "raw_wire_cyanheads_git-mcp-server",
           "chrome": "raw_wire_chrome-devtools-mcp", "datadog": "raw_wire_datadog_patched"}
d = pathlib.Path(tempfile.mkdtemp(prefix="soro-route-"))
toml = "".join(f'[[server]]\nname = "{n}"\ncommand = {json.dumps(sys.executable)}\nargs = [{json.dumps(str(HERE / "replay_server.py"))}, {json.dumps(str(FIX / (f + ".json")))}]\n\n'
               for n, f in servers.items())
seen = {}
class Fake(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        seen[self.path] = {"body": body, "auth": self.headers.get("Authorization")}
        if self.path == "/v1/chat/completions":
            user = body["messages"][1]["content"]
            lines = [l for l in user.splitlines() if l.startswith("[")]
            # fake model: pick the listed tool whose name contains "git_log", else abstain
            idx = next((i for i, l in enumerate(lines) if "git_log" in l), None)
            if "SLOW" in user:
                import time; time.sleep(5)
            think = '<think>Hmm, maybe {"tool": 0}? Let me check the list again.</think>\n'
            reply = {"choices": [{"message": {"content": think + f"```json\n{json.dumps({'tool': idx, 'confidence': 0.97})}\n```"}}]}
        elif self.path == "/route":
            names = [t["name"] for t in body["tools"]]
            pick = next((n for n in names if "delete_entities" in n), names[0])
            reply = {"action": "EXECUTE", "tool": pick, "confidence": 0.999, "scores": {n: (5.0 if n == pick else 0.1) for n in names}, "reason": "fake kev"}
        else:
            self.send_response(404); self.end_headers(); return
        data = json.dumps(reply).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
srv = HTTPServer(("127.0.0.1", 0), Fake); port = srv.server_address[1]
threading.Thread(target=srv.serve_forever, daemon=True).start()
(d / "soro.toml").write_text(toml + f'''[router]
engine = "embed"
[router.gate]
exec_p = 0.5
''')
ok = True
def check(c, what):
    global ok; ok &= bool(c); print(("PASS " if c else "FAIL ") + what, flush=True)
def route(req, *extra, env=None):
    p = subprocess.run([SORO, "-c", str(d / "soro.toml"), "route", req, "--json", *extra], capture_output=True, text=True,
                       timeout=300, env={**os.environ, **(env or {})})
    if p.returncode: print(p.stderr[-800:])
    return json.loads(p.stdout)

r = route("Show me the last 10 commits by alice")
check(r["shortlist_stage"] == "minilm" and len(r["shortlist"]) == 16, "MiniLM shortlist of 16 from 102 live tools")
check(r["pick"]["tool"] == "git__git_log" and r["decision"]["action"] == "EXECUTE", f"embed: read tool executes ({r['decision']})")
check((d / ".soro" / "embeddings.json").exists(), "tool embeddings cached on disk")
r = route("Forget everything about the entity OldVendor")
check(r["decision"]["action"] == "ASK" and "never auto-executed" in r["decision"]["reason"],
      f"embed: mutation -> ASK ({r['pick']['tool']})")

# any OpenAI-compatible LLM
llm_cfg = (d / "soro.toml").read_text().replace('engine = "embed"', f'engine = "llm"\nbase_url = "http://127.0.0.1:{port}/v1"\nmodel = "fake-model"\napi_key_env = "SORO_TEST_KEY"')
(d / "soro.toml").write_text(llm_cfg)
r = route("Show me the commit history", env={"SORO_TEST_KEY": "test-key-123"})
check(r["pick"]["engine"] == "llm:fake-model" and r["pick"]["tool"] == "git__git_log", "llm engine: picks via OpenAI-compatible API")
check(seen["/v1/chat/completions"]["body"]["model"] == "fake-model" and seen["/v1/chat/completions"]["auth"] == "Bearer test-key-123",
      "llm engine: model + key from api_key_env sent")
check(r["decision"]["action"] == "EXECUTE", "llm engine: read tool at 0.97 executes")
r = route("Write me a haiku about autumn", env={"SORO_TEST_KEY": "k"})
check(r["decision"]["action"] == "ABSTAIN", "llm engine: null tool -> ABSTAIN")
(d / "soro.toml").write_text(llm_cfg.replace('model = "fake-model"', 'model = "fake-model"\ntimeout_s = 1'))
r = route("SLOW show commit history", env={"SORO_TEST_KEY": "k"})
check("fallback:embed" in r["pick"]["engine"] and r["decision"]["action"] == "ASK", f"llm timeout -> embed fallback, ASK ({r['pick']['engine']})")
(d / "soro.toml").write_text(llm_cfg)
p = subprocess.run([SORO, "-c", str(d / "soro.toml"), "route", "x"], capture_output=True, text=True, env={k: v for k, v in os.environ.items() if k != "SORO_TEST_KEY"})
check(p.returncode == 0 and "SORO_TEST_KEY is not set" in p.stdout and "ASK" in p.stdout, "llm engine: missing key env -> fallback ASK, error shown")

# Soro-Kev over HTTP (soro-boro serve contract); fake Kev is 99.9% sure about a delete
kev_cfg = llm_cfg.split("[router]")[0] + f'[router]\nengine = "soro-http"\nurl = "http://127.0.0.1:{port}"\n'
(d / "soro.toml").write_text(kev_cfg)
r = route("Dump everything stored in your knowledge graph")
check(r["pick"]["engine"] == "soro-http" and "delete_entities" in (r["pick"]["tool"] or ""), "soro-http engine: Kev pick read back")
check(r["decision"]["action"] == "ASK", "gate: 0.999-confident delete is still ASK, not EXECUTE")
r = route("Dump everything stored", "--engine", "embed")
check(r["pick"]["engine"] == "embed", "--engine overrides config")
print("ALL PASS" if ok else "SOME FAILED"); sys.exit(0 if ok else 1)
