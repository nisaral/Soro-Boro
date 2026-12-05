"""`soro run` end to end with a scripted OpenAI-compatible fake model (no real API calls).
Upstream: tests/e2e/fake_server.py (shop__get_order read-only, shop__refund unannotated -> treated as a write).
  python tests/e2e/run_agent.py <abs path to soro binary>
"""
import json, os, pathlib, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
SORO, HERE = sys.argv[1], pathlib.Path(__file__).parent.resolve()
requests_seen = []

def tc(name, args, i=0):
    return {"id": f"call_{i}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}

class Model(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        requests_seen.append(body)
        msgs = body["messages"]
        task = msgs[1]["content"]
        tools_done = [m for m in msgs if m["role"] == "tool"]
        last = tools_done[-1]["content"] if tools_done else ""
        msg = {"role": "assistant", "content": ""}
        if "LOOPDIFF" in task:
            msg["tool_calls"] = [tc("shop__get_order", {"order": f"o{len(tools_done)}"})]
        elif "LOOP" in task:
            msg["content"] = "Checking again."
            msg["tool_calls"] = [tc("shop__get_order", {"order": "o1"})]
        elif not tools_done:
            msg["reasoning_content"] = "The user wants a refund; first I should look up the order."
            msg["content"] = "Looking up order o1."
            msg["tool_calls"] = [tc("shop__get_order", {"order": "o1"})]
        elif len(tools_done) == 1:
            msg["content"] = "<think>Order exists, amount 50. Refund it.</think>Refunding order o1."
            msg["tool_calls"] = [tc("shop__refund", {"order": "o1"}, 1)]
        else:
            msg["content"] = ("Refund done: " if "refund ok" in last else "Refund not done: ") + last[:80]
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 100, "completion_tokens": 20}}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)

srv = ThreadingHTTPServer(("127.0.0.1", 0), Model); port = srv.server_address[1]
threading.Thread(target=srv.serve_forever, daemon=True).start()

ok = True
def check(c, what):
    global ok; ok &= bool(c); print(("PASS " if c else "FAIL ") + what, flush=True)

def setup(extra=""):
    d = pathlib.Path(tempfile.mkdtemp(prefix="soro-run-"))
    (d / "soro.toml").write_text(f'''[[server]]
name = "shop"
command = {json.dumps(sys.executable)}
args = [{json.dumps(str(HERE / "fake_server.py"))}]

[run]
max_steps = 6
{extra}
[run.model]
base_url = "http://127.0.0.1:{port}/v1"
model = "scripted"
''')
    return d

def run(d, task, *flags):
    p = subprocess.run([SORO, "-c", str(d / "soro.toml"), "run", task, "--json", *flags], capture_output=True, text=True,
                       timeout=300, stdin=subprocess.DEVNULL)
    if p.returncode:
        print(p.stderr[-1000:])
    return json.loads(p.stdout)

# 1. Write without approval (non-interactive) -> declined, never executed
d = setup()
r = run(d, "Refund order o1")
check(r["outcome"]["status"] == "done" and "Refund not done" in r["outcome"]["answer"], f"done; refund declined ({r['outcome']})")
check(r["writes_declined"] == ["shop__refund"] and r["writes_run"] == [], "refund declined, not run")
wal = d / ".soro" / "wal.jsonl"
check(not wal.exists() or "refund" not in wal.read_text(), "no refund intent in the WAL (never reached upstream)")
log = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
check(any(e["event"] == "reasoning" and "look up the order" in e["text"] for e in log), "reasoning_content logged")
check(any(e["event"] == "reasoning" and "amount 50" in e["text"] for e in log), "inline <think> logged as reasoning")
sent_back = [m for m in requests_seen[-1]["messages"] if m["role"] == "assistant"]
check(all("<think>" not in (m.get("content") or "") for m in sent_back), "thinking stripped from history sent to the model")
check(all(t["function"]["name"].startswith("shop__") for t in requests_seen[-1]["tools"]), "tools offered as OpenAI function defs")

# 2. Approved with --yes-for -> runs once through the gateway
d = setup()
r = run(d, "Refund order o1", "--yes-for", "shop__refund")
check(r["writes_run"] == ["shop__refund"] and "Refund done" in r["outcome"]["answer"], "--yes-for: refund runs")
check("refund" in (d / ".soro" / "wal.jsonl").read_text(), "write went through the WAL")
r2 = run(d, "Refund order o1", "--yes-for", "shop__refund")
check(r2["writes_run"] == [] and "duplicate mutation blocked" in r2["outcome"]["answer"], "second run: guard blocks the duplicate refund")

# 3. Plan-only -> proposed, not run
d = setup()
r = run(d, "Refund order o1", "--plan-only")
check(r["writes_proposed"] == [{"tool": "shop__refund", "arguments": {"order": "o1"}}] and r["writes_run"] == [], "plan-only: refund proposed")

# 4. Stuck: same read forever -> warning, then stop
d = setup()
r = run(d, "LOOP check order o1")
check(r["outcome"]["status"] == "stuck", f"repeated identical call -> stuck ({r['outcome']}, {r['steps']} steps)")
log = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
check(any(e["event"] == "stuck_warning" for e in log), "stuck warning sent before stopping")

# 5. Budget: different calls every step -> max_steps
d = setup()
r = run(d, "LOOPDIFF check all orders")
check(r["outcome"] == {"status": "budget", "which": "max_steps (6)"} and r["steps"] == 6, "step budget enforced")
check(r["prompt_tokens"] == 600 and r["completion_tokens"] == 120, "token usage accounted")
print("ALL PASS" if ok else "SOME FAILED"); sys.exit(0 if ok else 1)
