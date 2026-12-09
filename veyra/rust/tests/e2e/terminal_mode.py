"""`soro run --terminal` end to end with a scripted model: observation digests, the verification gate,
the sandboxed fresh-context verifier, rollback with branch pruning, no-progress detection, FREEZE,
citation grounding and approval.
  python tests/e2e/terminal_mode.py <abs path to soro binary>
"""
import json, pathlib, subprocess, sys, tempfile, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SORO = sys.argv[1]
NL = chr(10)
ok = True
SEEN = {"after_rollback_has_garbage": None, "max_request_chars": 0, "aged_seen": False}


def check(c, what):
    global ok
    ok &= bool(c)
    print(("PASS " if c else "FAIL ") + what, flush=True)


def sh(cmd, i):
    return {"id": f"c{i}", "type": "function", "function": {"name": "shell", "arguments": json.dumps({"command": cmd})}}


def tool(name, args, i):
    return {"id": f"c{i}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}


SALVAGE_GEN = '<|channel|>commentary to=functions.shell <|constrain|>json<|message|>{"command":"cat > proof.v <<\'EOF\'\nTheorem t : A \\/ B.\nEOF"}'
PATCH_OK = "apply_patch <<'PATCH'\n*** Begin Patch\n*** Update File: calc.py\n@@\n def add(a, b):\n-    return a - b\n+    return a + b\n*** End Patch\nPATCH"
PATCH_BAD = "apply_patch <<'PATCH'\n*** Begin Patch\n*** Update File: calc.py\n@@\n-    return nothing_like_this\n+    return 1\n*** End Patch\nPATCH"
FIX = "printf 'def add(a, b):\\n    return a + b\\n' > calc.py"
GOOD_QUOTE = "Either party may terminate this Lease on ninety (90) days written notice to the other party."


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
        last = tools[-1]["content"] if tools else ""
        msg = {"role": "assistant", "content": ""}
        if "independent verifier" in sysm:
            # Tries to damage the workspace (must be undone), then passes.
            if n == 0:
                msg["tool_calls"] = [sh("rm -f calc.py && echo removed", 0)]
            else:
                msg["content"] = "Checked the tests.\nVERDICT: PASS"
        elif "BUILDFIX" in task:
            gate = any("verification gate" in u for u in users)
            if not gate:
                if n == 0:
                    msg["tool_calls"] = [sh("python spam.py", 0)]
                elif n == 1:
                    obs_id = last.split("observation `")[1].split("`")[0] if "observation `" in last else "none"
                    msg["tool_calls"] = [tool("read_obs", {"id": obs_id, "grep": "ERROR"}, 1)]
                else:
                    msg["content"] = "done"          # premature finish: the gate must catch it
            else:
                k = sum(1 for m in msgs[msgs.index(next(m for m in msgs if m["role"] == "user" and "verification gate" in m["content"])):] if m["role"] == "tool")
                if k == 0:
                    msg["tool_calls"] = [sh(FIX, 10)]
                elif k == 1:
                    msg["tool_calls"] = [sh("python test_calc.py", 11)]
                else:
                    msg["content"] = "Fixed add() and the tests pass."
        elif "ROLLBACK" in task:
            rolled = any("soro rollback" in u for u in users)
            if rolled:
                if SEEN["after_rollback_has_garbage"] is None:
                    SEEN["after_rollback_has_garbage"] = "garbage(" in json.dumps([m for m in msgs if m["role"] in ("assistant", "tool")])
                after = [m for m in msgs[[i for i, m in enumerate(msgs) if m["role"] == "user" and "soro rollback" in m["content"]][0]:] if m["role"] == "tool"]
                msg["tool_calls"] = [sh("cat calc.py", 30)] if not after else None
                if after:
                    msg.pop("tool_calls")
                    msg["content"] = "Reverted to the working version."
            elif n == 0:
                msg["tool_calls"] = [sh("echo 'garbage(' > calc.py", 20)]
            else:
                msg["tool_calls"] = [sh("python test_calc.py", 20 + n)]
        elif "REREAD" in task:
            # The fix-git pattern: the same unchanged file read through different commands, plus a
            # failing grep, interleaved.
            SEEN["max_request_chars"] = max(SEEN["max_request_chars"], len(json.dumps(msgs)))
            SEEN["aged_seen"] |= any("older output aged out" in str(m.get("content")) for m in msgs if m["role"] == "tool")
            if any("changed nothing or kept failing" in u for u in users):
                msg["content"] = "Stopping: I keep re-reading the same thing."
            else:
                cmds = ["sed -n '1,200p' spam.py", "cat -n spam.py", "grep -n NOPE spam.py", "python spam.py"]
                msg["tool_calls"] = [sh(cmds[n % 4], 90 + n)]
        elif "BADTOOL" in task:
            if not any("tool call was rejected" in u for u in users):
                err = json.dumps({"error": {"message": "tool call validation failed: attempted to call tool 'repo_browser' which was not in request.tools",
                                            "type": "invalid_request_error", "code": "tool_use_failed"}}).encode()
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err)))
                self.end_headers()
                self.wfile.write(err)
                return
            msg["content"] = "Recovered."
        elif "SALVAGE" in task:
            if n == 0:
                err = json.dumps({"error": {"message": "Failed to parse tool call arguments as JSON", "type": "invalid_request_error",
                                            "code": "tool_use_failed", "failed_generation": SALVAGE_GEN}}).encode()
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(err)))
                self.end_headers()
                self.wfile.write(err)
                return
            msg["content"] = "Wrote the proof."
        elif "APPLYPATCH" in task:
            if n == 0:
                msg["tool_calls"] = [sh(PATCH_BAD, 100)]
            elif n == 1:
                msg["tool_calls"] = [sh(PATCH_OK, 101)]
            elif n == 2:
                msg["tool_calls"] = [sh("python test_calc.py", 102)]
            else:
                msg["content"] = "Patched."
        elif "CRASHME" in task:
            if any("has been resumed" in u for u in users):
                SEEN["resume_saw_interrupt"] = any("interrupted while this call" in str(m.get("content")) for m in msgs if m["role"] == "tool")
                msg["content"] = "Resumed and finished."
            elif n == 0:
                msg["tool_calls"] = [sh("echo one > a.txt", 110)]
            else:
                msg["tool_calls"] = [sh("sleep 30 && echo late > late.txt", 111)]
        elif "NOEDIT" in task:
            # Runs the failing check again and again without changing anything.
            if any("changed nothing or kept failing" in u for u in users):
                msg["content"] = "The test fails and I could not fix it."
            else:
                msg["tool_calls"] = [sh("python test_calc.py", 80 + n)]
        elif "EMPTY" in task:
            if not any("reply was empty" in u for u in users):
                msg["content"] = ""
            else:
                msg["content"] = "Nothing to change."
        elif "THRASH" in task:
            msg["tool_calls"] = [sh(f"python missing_{n}.py", 40 + n)]
        elif "FREEZE" in task:
            if any("FREEZE & VERIFY" in u for u in users) and not any("refused during FREEZE" in t["content"] for t in tools):
                msg["tool_calls"] = [sh("rm -rf junk", 50)]
            elif any("refused during FREEZE" in t["content"] for t in tools):
                msg["content"] = "Stopping as asked."
            else:
                msg["tool_calls"] = [sh("ls", 51 + n)]
        elif "CITE" in task:
            gate = any("quotation not found" in u for u in users)
            if n == 0:
                msg["tool_calls"] = [sh("echo 'The lease says \"either party may end the lease at any time without any notice whatsoever\".' > memo.md", 60)]
            elif not gate:
                msg["content"] = "Memo written."
            elif n == 1:
                msg["tool_calls"] = [sh(f"echo 'The lease says \"{GOOD_QUOTE}\" (lease.txt).' > memo.md", 61)]
            else:
                msg["content"] = "Memo fixed with the verbatim clause."
        elif "APPROVE" in task:
            msg["tool_calls"] = [sh("echo x > made.txt", 70)] if n == 0 else None
            if n:
                msg.pop("tool_calls")
                msg["content"] = "ok"
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


srv = ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=srv.serve_forever, daemon=True).start()


def posix(p):
    if sys.platform != "win32":
        return str(p)
    return subprocess.run(["cygpath", "-u", str(p)], capture_output=True, text=True).stdout.strip()


def workspace(term="", max_steps=30, docs=None, container=False):
    d = pathlib.Path(tempfile.mkdtemp(prefix="soro-term-"))
    ws = d / "ws"
    ws.mkdir()
    (ws / "calc.py").write_text("def add(a, b):\n    return a - b\n")
    (ws / "test_calc.py").write_text("from calc import add\nassert add(2, 3) == 5, 'add is wrong'\nprint('ALL OK')\n")
    (ws / "spam.py").write_text("for i in range(300):\n    print('ERROR: disk on fire' if i == 150 else f'progress {i}')\n")
    (ws / "junk").mkdir()
    (d / "host").mkdir()
    corpus = ""
    if docs:
        (d / "corpus").mkdir()
        for k, v in docs.items():
            (d / "corpus" / k).write_text(v)
        corpus = f'[run.documents]\ncorpus_dir = {json.dumps(str(d / "corpus"))}\n'
    (d / "soro.toml").write_text(f'''[trace]
path = {json.dumps(str(d / "trace.jsonl"))}
wal = {json.dumps(str(d / "wal.jsonl"))}
[run]
max_steps = {max_steps}
max_wall_s = 300
[run.terminal]
workdir = {json.dumps(str(d / "host") if container else str(ws))}
{f"exec_prefix = ['env']{NL}container_root = {json.dumps(posix(ws))}" if container else ""}
cmd_timeout_s = 30
{term}
{corpus}
[run.model]
base_url = "http://127.0.0.1:{srv.server_address[1]}/v1"
model = "scripted"
''')
    return d, ws


def run(d, task, *flags):
    p = subprocess.run([SORO, "-c", str(d / "soro.toml"), "run", "--terminal", task, "--json", *flags], capture_output=True,
                       text=True, encoding="utf-8", timeout=300, stdin=subprocess.DEVNULL)
    if p.returncode or not p.stdout.strip():
        print(p.stderr[-2000:])
    r = json.loads(p.stdout)
    r["events"] = [json.loads(l) for l in open(r["log"], encoding="utf-8")]
    return r


def ev(r, kind):
    return [e for e in r["events"] if e["event"] == kind]


# A. fingerprint, observation digest + read_obs, premature finish caught by the gate, verifier sandbox
d, ws = workspace()
r = run(d, "BUILDFIX Fix calc.py so that `python test_calc.py` passes.", "--yes-for", "shell")
start = ev(r, "start")[0]
check(start["fingerprint_ms"] < 100 and "calc.py" in json.dumps([e for e in ev(r, "msg") if e["message"]["role"] == "user"][0]), f"zero-turn fingerprint injected ({start['fingerprint_ms']} ms)")
check(start["contract"]["commands"] == ["python test_calc.py"], "acceptance contract extracted (the task's check command)")
tool_msgs = [e["message"]["content"] for e in ev(r, "msg") if e["message"]["role"] == "tool"]
check("300 lines of output stored as observation" in tool_msgs[0] and "151: ERROR: disk on fire" in tool_msgs[0] and len(tool_msgs[0].splitlines()) < 40,
      "300-line output replaced by a digest with the error anchor")
check("151: ERROR: disk on fire" in tool_msgs[1], "read_obs greps the stored observation")
check(len(r["verifications"]) == 2 and not r["verifications"][0]["passed"] and r["verifications"][1]["passed"],
      f"gate blocked the premature finish, then passed ({[v['passed'] for v in r['verifications']]})")
check("python test_calc.py" in json.dumps(r["verifications"][0]["failures"]), "gate failure names the failing check")
check(r["outcome"]["status"] == "done" and (ws / "calc.py").read_text().strip().endswith("return a + b"),
      "verifier's `rm calc.py` was undone (verification is sandboxed)")
check(len(ev(r, "checkpoint")) >= 2 and all(c["wal_seq"] is not None for c in ev(r, "checkpoint")), "checkpoints are linked to WAL sequence numbers")

# B. bad edit -> repeated failing check -> rollback to the clean checkpoint, failed branch pruned
d, ws = workspace("check_fail_limit = 3\nverify_llm = false")
r = run(d, "ROLLBACK Rename nothing; just keep `python test_calc.py` passing.", "--yes-for", "shell")
rb = ev(r, "rollback")
check(len(rb) == 1 and rb[0]["restored"]["restored"] == ["calc.py"], f"rollback restored calc.py ({rb[0]['restored'] if rb else None})")
check((ws / "calc.py").read_text() == "def add(a, b):\n    return a - b\n", "workspace back to the checkpoint content")
check(SEEN["after_rollback_has_garbage"] is False, "failed branch pruned: the model never sees the bad edit again")
pm = [e["message"]["content"] for e in ev(r, "msg") if "soro rollback" in str(e["message"].get("content"))]
check(pm and "garbage(" in pm[0] and "different approach" in pm[0], "post-mortem lists what failed")

# C. different commands, no effect -> no-progress -> rollbacks -> warning -> stuck
d, ws = workspace("stuck_threshold = 3\nmax_rollbacks = 1\nverify_llm = false", max_steps=30)
r = run(d, "THRASH try things", "--yes-for", "shell")
# (nothing changed on disk, so there is nothing to roll back: warn, then stop)
check(r["outcome"]["status"] == "stuck" and not ev(r, "rollback") and ev(r, "stuck_warning"),
      f"no-progress by exit code + fs delta despite different commands ({r['outcome']['status']}, {r['steps']} steps)")

# D. phase controller: EXECUTE then FREEZE, risky command refused
d, ws = workspace("verify = false", max_steps=8)
r = run(d, "FREEZE look around", "--yes-for", "shell")
phases = [e["phase"] for e in ev(r, "phase")]
check(phases == ["EXECUTE", "FREEZE"], f"phases advance EXECUTE -> FREEZE ({phases})")
check(ev(r, "freeze_blocked_cmd") and (ws / "junk").exists(), "rm -rf refused during FREEZE")

# E. document task: fabricated quote blocked with the nearest real passage, then fixed
lease = ("LEASE AGREEMENT\nSection 9. Termination. " + GOOD_QUOTE + "\nSection 10. Rent is due monthly.")
d, ws = workspace("verify_llm = false", docs={"lease.txt": lease})
r = run(d, "CITE Write memo.md that quotes the termination clause verbatim.", "--yes-for", "shell")
f = json.dumps(r["verifications"][0]["failures"]) if r["verifications"] else ""
check("quotation not found verbatim" in f and "ninety (90) days" in f, "fabricated quote rejected, nearest real clause shown")
check(r["verifications"][-1]["passed"] and GOOD_QUOTE in (ws / "memo.md").read_text(), "verbatim quote passes the gate")

# G. failing check repeated with no edits: no pointless rollback (nothing to restore), a warning instead
d, ws = workspace("check_fail_limit = 3\nverify = false")
r = run(d, "NOEDIT check things", "--yes-for", "shell")
check(not ev(r, "rollback") and ev(r, "stuck_warning") and r["outcome"]["status"] == "done",
      f"no rollback when the workspace is unchanged since the clean checkpoint ({len(ev(r, 'rollback'))} rollbacks)")

# H. empty reply is not a finish
d, ws = workspace("verify = false")
r = run(d, "EMPTY reply")
check(ev(r, "empty_reply") and r["outcome"]["answer"] == "Nothing to change.", "empty reply nudged once, not accepted as the answer")

# I. container mode (exec prefix + container_root): the same gate, verifier sandbox and rollback,
#    with snapshots, checkpoints (tar out/in) and file checks done through the exec prefix.
d, ws = workspace(container=True)
r = run(d, "BUILDFIX Fix calc.py so that `python test_calc.py` passes.", "--yes-for", "shell")
check(r["outcome"]["status"] == "done" and [v["passed"] for v in r["verifications"]] == [False, True]
      and (ws / "calc.py").read_text().strip().endswith("return a + b"),
      f"container: gate + fix + sandboxed verifier ({[v['passed'] for v in r['verifications']]})")
check(not (d / "host" / "calc.py").exists() and (d / "host" / ".soro").exists(), "container: soro state on the host, work in the container")
check("cwd: " in json.dumps([e for e in ev(r, "msg") if e["message"]["role"] == "user"][0]), "container: fingerprint probed inside the container")
d, ws = workspace("check_fail_limit = 3\nverify_llm = false", container=True)
SEEN["after_rollback_has_garbage"] = None
r = run(d, "ROLLBACK Rename nothing; just keep `python test_calc.py` passing.", "--yes-for", "shell")
check(len(ev(r, "rollback")) == 1 and (ws / "calc.py").read_text() == "def add(a, b):\n    return a - b\n",
      "container: rollback restores the workspace through tar")

# K. read dedupe + observation aging (the fix-git re-read loop)
d, ws = workspace("verify = false\nstuck_threshold = 4")
r = run(d, "REREAD look at spam.py")
dd = ev(r, "read_dedupe")
check(len(dd) >= 2 and any("cat -n" in x["command"] for x in dd), f"repeated reads of an unchanged file deduped across sed/cat -n/grep ({len(dd)} stubs)")
check(ev(r, "stuck_warning") and r["outcome"]["status"] == "done" and r["steps"] <= 12,
      f"dedupe hits count as no progress: warned and finished in {r['steps']} steps")
check(SEEN["aged_seen"], "older outputs aged out of the request context")
stub = [e["message"]["content"] for e in ev(r, "msg") if e["message"]["role"] == "tool" and "same output as" in str(e["message"]["content"])]
check(stub and len(stub[0]) < 400, "dedupe reply is a short stub, not the file again")

# L. rejected call with failed_generation (raw newlines, Coq backslash): repaired and run, intact
d, ws = workspace("verify = false")
r = run(d, "SALVAGE write the proof", "--yes-for", "shell")
check(ev(r, "tool_call_salvaged") and not ev(r, "bad_tool_call") and (ws / "proof.v").exists()
      and (ws / "proof.v").read_text().strip() == "Theorem t : A \\/ B.",
      "rejected call salvaged from failed_generation, run through the gate, backslashes kept literal")

# M. apply_patch (Codex patch format) implemented by the harness, local and in a container
for container in (False, True):
    d, ws = workspace("verify_llm = false", container=container)
    r = run(d, "APPLYPATCH fix calc.py so that `python test_calc.py` passes", "--yes-for", "shell")
    tools = [e["message"]["content"] for e in ev(r, "msg") if e["message"]["role"] == "tool"]
    where = "container" if container else "local"
    check("does not match" in tools[0] and "Success" in tools[1] and "M calc.py" in tools[1], f"apply_patch ({where}): bad hunk rejected clearly, good patch applied")
    check((ws / "calc.py").read_text() == "def add(a, b):\n    return a + b\n" and r["verifications"][-1]["passed"],
          f"apply_patch ({where}): file patched exactly, gate passed")

# N. crash mid-command, then --resume: the conversation continues; the in-flight call is not re-run
import time as _time
d, ws = workspace("verify = false")
p = subprocess.Popen([SORO, "-c", str(d / "soro.toml"), "run", "--terminal", "CRASHME do two things", "--json", "--yes-for", "shell"],
                     stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=subprocess.DEVNULL)
for _ in range(200):
    if (ws / "a.txt").exists():
        break
    _time.sleep(0.1)
_time.sleep(2.0)                     # the `sleep 30` call is now in flight
p.kill(); p.wait()
logs = sorted((d / "runs").glob("run-*.jsonl"))
rid = logs[-1].stem if logs else None
r2 = subprocess.run([SORO, "-c", str(d / "soro.toml"), "run", "--terminal", "--resume", rid, "--json", "--yes-for", "shell"],
                    capture_output=True, text=True, encoding="utf-8", timeout=120, stdin=subprocess.DEVNULL)
rr = json.loads(r2.stdout) if r2.stdout.strip() else {}
evs = [json.loads(l) for l in open(logs[-1], encoding="utf-8")] if logs else []
check(rr.get("outcome", {}).get("status") == "done" and rr.get("resumed_from") == rid, f"--resume continued the crashed run ({rr.get('outcome')})")
check(SEEN.get("resume_saw_interrupt") and [e for e in evs if e["event"] == "resumed"][0]["interrupted_calls"],
      "the interrupted call is reported to the model, not re-run")
check(sum(1 for e in evs if e["event"] == "shell" and "sleep 30" in e["command"]) == 0 and not (ws / "late.txt").exists(),
      "no second execution of the in-flight command")
check(len([e for e in evs if e["event"] == "start"]) == 1 and evs[-1]["event"] == "end", "one log, one start, ends cleanly after resume")

# J. provider rejects a hallucinated tool (Groq tool_use_failed): recover instead of ending the run
d, ws = workspace("verify = false")
r = run(d, "BADTOOL do it")
check(r["outcome"]["status"] == "done" and ev(r, "bad_tool_call"), f"bad tool call recovered ({r['outcome']['status']})")

# F. approval: without --yes-for, a mutating command is declined; reads still run
d, ws = workspace("verify = false")
r = run(d, "APPROVE make a file")
check(not (ws / "made.txt").exists() and r["writes_declined"] == ["shell"], "mutating shell command needs approval")

# L. ablation switches and intervention events (each heuristic can be turned off on its own)
d, ws = workspace()
r = run(d, "BUILDFIX Fix calc.py so that `python test_calc.py` passes.", "--yes-for", "shell")
check(ev(r, "verifier_rejected_finish") and ev(r, "digest_truncated")[0]["lines"] == 300,
      "events: verifier_rejected_finish and digest_truncated logged")
d, ws = workspace()
r = run(d, "BUILDFIX Fix calc.py so that `python test_calc.py` passes.", "--yes-for", "shell", "--no-verifier")
check(r["outcome"]["status"] == "done" and not r["verifications"] and not ev(r, "verifier_rejected_finish"),
      "--no-verifier: premature finish accepted, no gate")
d, ws = workspace()
r = run(d, "BUILDFIX Fix calc.py so that `python test_calc.py` passes.", "--yes-for", "shell", "--no-digest")
first = [e["message"]["content"] for e in ev(r, "msg") if e["message"]["role"] == "tool"][0]
check(len(first.splitlines()) == 301 and not ev(r, "digest_truncated"), "--no-digest: the 300-line output goes in whole")
d, ws = workspace("check_fail_limit = 3\nverify_llm = false")
SEEN["after_rollback_has_garbage"] = None
r = run(d, "ROLLBACK Rename nothing; just keep `python test_calc.py` passing.", "--yes-for", "shell")
check(ev(r, "rollback_triggered") and ev(r, "rollback_triggered")[0]["reason"] == "check_failures", "event: rollback_triggered with its reason")
d, ws = workspace("check_fail_limit = 3\nverify_llm = false", max_steps=12)
r = run(d, "ROLLBACK Rename nothing; just keep `python test_calc.py` passing.", "--yes-for", "shell", "--no-rollback")
check(not ev(r, "rollback") and ev(r, "rollback_triggered") and not ev(r, "rollback_triggered")[0]["enabled"]
      and "garbage(" in (ws / "calc.py").read_text(), "--no-rollback: triggered but nothing restored")
d, ws = workspace("verify = false", max_steps=8)
r = run(d, "FREEZE look around", "--yes-for", "shell", "--no-freeze")
check("FREEZE" not in [e["phase"] for e in ev(r, "phase")] and not ev(r, "freeze_blocked_cmd"), "--no-freeze: no FREEZE phase, nothing refused")
d, ws = workspace("verify = false\nstuck_threshold = 4")
r = run(d, "REREAD look at spam.py")
check(ev(r, "aging_evicted") and ev(r, "end")[0]["aging_evictions"] == len(ev(r, "aging_evicted")), "event: aging_evicted, once per output")
d, ws = workspace("verify = false\nstuck_threshold = 4")
SEEN["aged_seen"] = False
r = run(d, "REREAD look at spam.py", "--no-aging")
check(not SEEN["aged_seen"] and not ev(r, "aging_evicted"), "--no-aging: every output stays whole in the request")

print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
