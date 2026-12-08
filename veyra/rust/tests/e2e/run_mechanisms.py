"""`soro run` mechanisms from the harness-evolution article: deliverable_landing and loop_break.
Scripted model + rich_server.py (real file writes).
  python tests/e2e/run_mechanisms.py <abs path to soro binary>
"""
import json, pathlib, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SORO, HERE = sys.argv[1], pathlib.Path(__file__).parent.resolve()
ok = True


def check(c, what):
    global ok
    ok &= bool(c)
    print(("PASS " if c else "FAIL ") + what, flush=True)


def tc(name, args, i=0):
    return {"id": f"call_{i}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}


class Model(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        msgs = body["messages"]
        task = next(m["content"] for m in msgs if m["role"] == "user")
        done = [m for m in msgs if m["role"] == "tool"]
        msg = {"role": "assistant", "content": ""}
        if "LANDFILE" in task:
            # writes the deliverable under the wrong name, then says done
            out = task.split("into ")[1].split()[0]
            if not done:
                msg["tool_calls"] = [tc("r__write_file", {"path": str(pathlib.Path(out).with_name("draft.md")), "content": "# Memo\nbody"})]
            else:
                msg["content"] = "done"
        elif "LANDANSWER" in task:
            msg["content"] = "MEMO: " + "the analysis " * 30      # answer only, never writes
        elif "CYCLE" in task:
            msg["tool_calls"] = [tc("r__lookup", {"q": "a" if len(done) % 2 == 0 else "b"}, len(done))]
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


srv = ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=srv.serve_forever, daemon=True).start()


def setup(mech):
    d = pathlib.Path(tempfile.mkdtemp(prefix="soro-mech-"))
    (d / "soro.toml").write_text(f'''[[server]]
name = "r"
command = {json.dumps(sys.executable)}
args = [{json.dumps(str(HERE / "rich_server.py"))}]

[run]
max_steps = 10
[run.mechanisms]
{mech}
[run.model]
base_url = "http://127.0.0.1:{srv.server_address[1]}/v1"
model = "scripted"
''')
    return d


def run(d, task, *flags):
    p = subprocess.run([SORO, "-c", str(d / "soro.toml"), "run", task, "--json", *flags], capture_output=True,
                       text=True, timeout=300, stdin=subprocess.DEVNULL)
    if p.returncode and not p.stdout.strip():
        print(p.stderr[-1500:])
    return json.loads(p.stdout)


def events(r):
    return [json.loads(l)["event"] for l in open(r["log"], encoding="utf-8")]


# deliverable_landing: file written under another name -> landed at the exact path
for on in (False, True):
    d = setup(f"deliverable_landing = {'true' if on else 'false'}")
    target = d / "output" / "memo.md"
    r = run(d, f"LANDFILE write the memo into {target} please", "--yes-for", "r__write_file")
    if on:
        check(target.exists() and target.read_text() == "# Memo\nbody" and "deliverable_landed" in events(r),
              "deliverable_landing: lands the run's own draft at the exact requested path")
    else:
        check(not target.exists(), "deliverable_landing off: missing deliverable stays missing")

# landing from the final answer, still gated: without approval the write is declined
d = setup("deliverable_landing = true")
target = d / "output" / "memo.txt"
r = run(d, f"LANDANSWER write the memo into {target} please", "--yes-for", "r__write_file")
check(target.exists() and target.read_text().startswith("MEMO:"), "deliverable_landing: lands a substantial final answer")
d = setup("deliverable_landing = true")
target = d / "output" / "memo.txt"
r = run(d, f"LANDANSWER write the memo into {target} please")
check(not target.exists() and r["writes_run"] == [], f"deliverable_landing respects approval: no --yes-for, no write ({r['writes_declined']})")
d = setup("deliverable_landing = true")
target = d / "output" / "memo.txt"
r = run(d, f"LANDANSWER write the memo into {target} please", "--plan-only")
check(not target.exists(), "deliverable_landing does nothing under --plan-only")

# loop_break: A, B, A, B cycle of reads (duplicate writes are already blocked by the guard)
d = setup("loop_break = false")
r = run(d, "CYCLE keep looking")
check(r["outcome"]["status"] == "budget", f"loop_break off: an A/B cycle runs to the step budget ({r['outcome']['status']})")
d = setup("loop_break = true")
r = run(d, "CYCLE keep looking")
check(r["outcome"]["status"] == "stuck" and "loop_detected" in events(r) and r["steps"] < 10,
      f"loop_break: an A/B cycle is warned then stopped ({r['outcome']['status']}, {r['steps']} steps)")

print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
