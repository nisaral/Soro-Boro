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
        if "RETRY_ONCE" in task and len([r for r in requests_seen if "RETRY_ONCE" in r["messages"][1]["content"]]) == 1:
            self.send_response(429); self.send_header("Retry-After", "0"); self.end_headers(); self.wfile.write(b"rate limit")
            return
        if "BADCALL" in task and not any("rejected as invalid" in str(m.get("content")) for m in msgs):
            data = json.dumps({"error": {"message": "tool call validation failed: parameters for tool shop__get_order did not match schema: errors: [missing properties: 'order']",
                                         "type": "invalid_request_error", "code": "tool_use_failed"}}).encode()
            self.send_response(400); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
            return
        if "CRASH_BEFORE_FINAL" in task and len(tools_done) == 2 and not os.environ.get("ALLOW_FINAL_AFTER_CRASH"):
            self.send_response(503); self.end_headers(); self.wfile.write(b"temporary outage")
            return
        msg = {"role": "assistant", "content": ""}
        if "BADJSON" in task:
            if not tools_done:
                msg["tool_calls"] = [{"id": "c0", "type": "function", "function": {"name": "shop__get_order", "arguments": "{'order': 'o1',}"}}]
            else:
                msg["content"] = "got: " + last[:30]
        elif "DELIVER" in task:
            if not tools_done:
                msg["tool_calls"] = [tc("shop__refund", {"order": "o2"})]
            elif not any("does not exist yet" in str(m.get("content")) for m in msgs):
                msg["content"] = "done"
            else:
                msg["content"] = "cannot create the receipt file: no file tool"
        elif "EMPTYONCE" in task:
            if not any("reply was empty" in str(m.get("content")) for m in msgs):
                msg["content"] = ""          # model stops with nothing
            else:
                msg["content"] = "final: all good"
        elif "FINDTOOLS" in task:
            if not tools_done:
                msg["tool_calls"] = [tc("soro_find_tools", {"query": "look up an order"})]
            elif len(tools_done) == 1:
                msg["tool_calls"] = [tc("shop__get_order", {"order": "o9"}, 1)]
            else:
                msg["content"] = "found: " + last[:40]
        elif "SAMEERR" in task:
            msg["tool_calls"] = [tc("shop__refund", {"order": f"locked{len(tools_done)}"})]
        elif "LOOPDIFF" in task:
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
names = [t["function"]["name"] for t in requests_seen[-1]["tools"]]
check(all(n.startswith("shop__") or n == "soro_find_tools" for n in names) and "soro_find_tools" in names,
      "tools offered as OpenAI function defs, plus the soro_find_tools escape hatch")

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

# 6. Retry on transient HTTP 429
d = setup("max_retries = 2\nretry_backoff_ms = 20\n")
r = run(d, "RETRY_ONCE Refund order o1", "--yes-for", "shop__refund")
check(r["outcome"]["status"] == "done" and "Refund done" in r["outcome"]["answer"], "HTTP 429 retried and succeeded")

# 7. [run.verify] read-back after mutating call
d = setup('\n[run.verify]\n"shop__refund" = "shop__get_order"\n')
r = run(d, "Refund order o1", "--yes-for", "shop__refund")
check(len(r.get("verifications", [])) == 1 and r["verifications"][0]["verify_tool"] == "shop__get_order" and r["verifications"][0]["ok"],
      "[run.verify] ran read-back after refund")

# 8. [policy] deny overrides --yes-for
d = setup('\n[[policy.rule]]\ntool = "shop__refund"\naction = "deny"\nreason = "refund freeze"\n')
r = run(d, "Refund order o1", "--yes-for", "shop__refund")
check(r["writes_run"] == [] and "denied by [policy]" in r["outcome"]["answer"], "[policy] deny blocks --yes-for refund")

# 9. --resume after mid-run LLM 503 outage finishes without duplicating writes
d = setup("max_retries = 0\n")
r_err = run(d, "CRASH_BEFORE_FINAL Refund order o1", "--yes-for", "shop__refund")
check(r_err["outcome"]["status"] == "error" and r_err["writes_run"] == ["shop__refund"], "pre-crash run completed refund then errored on final LLM call")
os.environ["ALLOW_FINAL_AFTER_CRASH"] = "1"
p_res = subprocess.run([SORO, "-c", str(d / "soro.toml"), "run", "--resume", r_err["id"], "--yes-for", "shop__refund", "--json"],
                       capture_output=True, text=True, timeout=300, stdin=subprocess.DEVNULL)
r_res = json.loads(p_res.stdout) if p_res.returncode == 0 else {}
wal_outcomes = [json.loads(l) for l in (d / ".soro" / "wal.jsonl").read_text(encoding="utf-8").splitlines()
                if json.loads(l).get("kind") == "outcome" and json.loads(l).get("tool") == "refund"]
check(r_res.get("resumed_from") == r_err["id"] and r_res.get("outcome", {}).get("status") == "done" and len(wal_outcomes) == 1,
      f"--resume completed with 1 WAL outcome (resumed={r_res.get('resumed_from')}, outcomes={len(wal_outcomes)})")

# 10. --ephemeral writes no plaintext run logs into .soro/runs/
d = setup()
r_eph = run(d, "Refund order o1", "--ephemeral")
runs_dir = d / ".soro" / "runs"
saved_runs = list(runs_dir.glob("*.jsonl")) if runs_dir.exists() else []
check(r_eph["outcome"]["status"] == "done" and r_eph["log"] is None and len(saved_runs) == 0,
      f"--ephemeral omitted .soro/runs log (log={r_eph['log']}, files={len(saved_runs)})")

# Provider rejects the model's malformed tool call (Groq-style 400 tool_use_failed): told, retries, finishes
d = setup()
r = run(d, "BADCALL Refund order o1", "--yes-for", "shop__refund")
log = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
check(r["outcome"]["status"] == "done" and r["writes_run"] == ["shop__refund"], f"malformed tool call recovered ({r['outcome']})")
check(sum(e["event"] == "bad_tool_call" for e in log) == 1, "bad_tool_call logged once")
# Different arguments, same upstream error every time -> warning, then stuck (not a step-budget burn)
d = setup()
r = run(d, "SAMEERR refund the locked orders", "--yes-for", "shop__refund")
log = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
check(r["outcome"]["status"] == "stuck" and "same tool error" in r["outcome"]["detail"] and r["steps"] < 6,
      f"repeated identical tool error -> stuck early ({r['outcome']}, {r['steps']} steps)")
check(any(e["event"] == "stuck_warning" and e.get("same_error") for e in log), "same-error warning sent first")
# soro_find_tools: searches the catalog, never goes upstream, found tools are offered next step
d = setup()
n_before = len(requests_seen)
r = run(d, "FINDTOOLS check order o9")
log = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
fe = [e for e in log if e["event"] == "find_tools"]
offered2 = [t["function"]["name"] for t in requests_seen[n_before + 1]["tools"]]
check(r["outcome"]["status"] == "done" and fe and "shop__get_order" in fe[0]["found"] and "shop__get_order" in offered2,
      f"soro_find_tools result offered next step ({r['outcome']})")
# Empty turn is not accepted as the answer: nudged once, then the real answer
d = setup()
r = run(d, "EMPTYONCE say something")
check(r["outcome"] == {"status": "done", "answer": "final: all good"}, f"empty reply nudged once ({r['outcome']})")
# json_repair (flag): malformed args repaired locally; off -> model gets an error instead
d = setup("""[run.mechanisms]
json_repair = true
""")
r = run(d, "BADJSON look up o1")
check(r["outcome"]["answer"].startswith("got: get_order ok"), f"json_repair on: call runs ({r['outcome']})")
d = setup()
r = run(d, "BADJSON look up o1")
check("not a JSON object" in r["outcome"]["answer"] or r["outcome"]["answer"].startswith("got: soro:"), f"json_repair off: error to model ({r['outcome']})")

# deliverable_check (flag): task names an output file that was never created -> nudged once
d = setup("""[run.mechanisms]
deliverable_check = true
""")
target = (d / "receipt.txt").as_posix()
r = run(d, f"DELIVER refund order o2 and write a receipt into {target}", "--yes-for", "shop__refund")
log = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
check(any(e["event"] == "deliverable_missing" for e in log) and "cannot create" in r["outcome"]["answer"],
      f"deliverable_check nudges about the missing file ({r['outcome']})")
print("ALL PASS" if ok else "SOME FAILED"); sys.exit(0 if ok else 1)
