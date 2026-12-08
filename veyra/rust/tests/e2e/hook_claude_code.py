"""End-to-end test for `soro hook claude-code` and `soro init/doctor/restore claude-code`."""
import json
import pathlib
import subprocess
import sys
import tempfile

SORO = sys.argv[1]
ok = True


def check(cond, what):
    global ok
    ok &= bool(cond)
    print(("PASS " if cond else "FAIL ") + what)


def run_hook(cwd, payload, raw=None, rc=0):
    p = subprocess.run(
        [SORO, "hook", "claude-code"],
        input=raw if raw is not None else json.dumps(payload),
        capture_output=True,
        text=True,
        cwd=str(cwd),
        timeout=30,
    )
    assert p.returncode == rc, f"hook rc={p.returncode}: {p.stderr}"
    return json.loads(p.stdout) if rc == 0 else p.stderr


def decision(r):
    return r.get("hookSpecificOutput", {}).get("permissionDecision")  # None = defer to Claude Code


d = pathlib.Path(tempfile.mkdtemp(prefix="soro-hook-e2e-"))

# 1. PreToolUse: destructive Bash denied
r = run_hook(d, {
    "session_id": "s1",
    "cwd": str(d),
    "hook_event_name": "PreToolUse",
    "tool_name": "Bash",
    "tool_input": {"command": "rm -rf /"},
})
check(r["hookSpecificOutput"]["permissionDecision"] == "deny", "destructive rm -rf / denied")

# 2. PreToolUse: out-of-workspace Write denied
r = run_hook(d, {
    "session_id": "s1",
    "cwd": str(d),
    "hook_event_name": "PreToolUse",
    "tool_name": "Write",
    "tool_input": {"file_path": "../../outside.txt", "content": "bad"},
})
check(r["hookSpecificOutput"]["permissionDecision"] == "deny", "out-of-workspace Write denied")

# 3. PreToolUse: no objection -> no decision emitted (Claude Code's own permissions apply; never widened)
r = run_hook(d, {
    "session_id": "s1",
    "cwd": str(d),
    "hook_event_name": "PreToolUse",
    "tool_name": "Read",
    "tool_input": {"file_path": "README.md"},
})
check(decision(r) is None, "read-only Read: defers to Claude Code permissions")
r = run_hook(d, {"session_id": "s1", "cwd": str(d), "hook_event_name": "PreToolUse",
                 "tool_name": "WebFetch", "tool_input": {"url": "https://example.com"}})
check(decision(r) is None, "WebFetch is not auto-allowed past Claude Code's permission prompt")

# 4. PreToolUse: safe Bash defers, PostToolUse logs WAL, duplicate denied
bash_payload = {
    "session_id": "s1",
    "cwd": str(d),
    "hook_event_name": "PreToolUse",
    "tool_name": "Bash",
    "tool_input": {"command": "cargo check --quiet"},
}
r = run_hook(d, bash_payload)
check(decision(r) is None, "non-denied Bash defers to Claude Code permissions")

post_ok = dict(bash_payload, hook_event_name="PostToolUse", tool_response={"exitCode": 0, "stdout": "sensitive_token_xyz"})
run_hook(d, post_ok)

r_dup = run_hook(d, bash_payload)
check(r_dup["hookSpecificOutput"]["permissionDecision"] == "deny", "duplicate Bash blocked after PostToolUse WAL")

wal_txt = (d / ".soro" / "wal.jsonl").read_text(encoding="utf-8")
check("cargo check" not in wal_txt and "sensitive_token_xyz" not in wal_txt, "WAL never stores raw args or outputs")

v = subprocess.run([SORO, "-c", str(d / "soro.toml"), "wal", "verify"], capture_output=True, text=True)
# Create empty soro.toml only for wal verify CLI default path check
(d / "soro.toml").write_text("", encoding="utf-8")
v = subprocess.run([SORO, "-c", str(d / "soro.toml"), "wal", "verify"], capture_output=True, text=True)
check(v.returncode == 0 and "intact" in v.stdout, "soro wal verify intact on hook WAL")
(d / "soro.toml").unlink()

# 5. Repeated failing command triggers no-progress deny (default max_identical_reads = 5)
fail_pre = {
    "session_id": "s_fail",
    "cwd": str(d),
    "hook_event_name": "PreToolUse",
    "tool_name": "Bash",
    "tool_input": {"command": "npm run broken"},
}
fail_post = dict(fail_pre, hook_event_name="PostToolUse", tool_response={"exitCode": 1, "stderr": "fail"})
for _ in range(5):
    r_f = run_hook(d, fail_pre)
    assert decision(r_f) is None
    run_hook(d, fail_post)
r_stop = run_hook(d, fail_pre)
check(r_stop["hookSpecificOutput"]["permissionDecision"] == "deny", "repeated identical failing Bash stopped")

# 5b. Fail closed: a broken PreToolUse payload exits 2 (Claude Code blocks the call); Post exits 1
err = run_hook(d, None, raw='{"hook_event_name":"PreToolUse","tool_name":"Bash"', rc=2)
check("blocked" in err, "malformed PreToolUse payload -> exit 2, tool blocked")
err = run_hook(d, None, raw='{"hook_event_name":"PostToolUse"}', rc=1)
check("not recorded" in err, "PostToolUse error -> exit 1 (non-blocking)")

# 5c. Parallel hooks (Claude Code runs tool calls concurrently): no crashes, WAL chain intact
import concurrent.futures as cf
pd = pathlib.Path(tempfile.mkdtemp(prefix="soro-hook-par-"))
def par(i):
    ev = "PreToolUse" if i % 2 == 0 else "PostToolUse"
    pl = {"session_id": "p", "cwd": str(pd), "hook_event_name": ev, "tool_name": "Edit",
          "tool_input": {"file_path": str(pd / f"f{i // 2}.txt")}, "tool_response": {"ok": True}}
    return subprocess.run([SORO, "hook", "claude-code"], input=json.dumps(pl), capture_output=True,
                          text=True, cwd=str(pd), timeout=60).returncode
with cf.ThreadPoolExecutor(16) as ex:
    rcs = list(ex.map(par, range(60)))
(pd / "soro.toml").write_text("", encoding="utf-8")
v = subprocess.run([SORO, "-c", str(pd / "soro.toml"), "wal", "verify"], capture_output=True, text=True)
check(rcs.count(0) == 60 and v.returncode == 0 and "intact" in v.stdout, f"60 parallel hooks: all rc=0, WAL intact ({v.stdout.strip()[-40:]})")

# 6. `soro init claude-code`, `soro doctor claude-code`, `soro restore claude-code`
proj = pathlib.Path(tempfile.mkdtemp(prefix="soro-init-e2e-"))
(proj / ".claude").mkdir()
orig_mcp = '{\n  "mcpServers": {\n    "demo": { "command": "python", "args": ["srv.py"] }\n  }\n}\n'
orig_set = '{\n  "model": "sonnet"\n}\n'
(proj / ".mcp.json").write_text(orig_mcp, encoding="utf-8")
(proj / ".claude" / "settings.json").write_text(orig_set, encoding="utf-8")

p_init = subprocess.run([SORO, "init", "claude-code", "--project-dir", str(proj)], capture_output=True, text=True)
check(p_init.returncode == 0, f"soro init claude-code rc=0 ({p_init.stdout.strip()})")

p_doc = subprocess.run([SORO, "doctor", "claude-code", "--project-dir", str(proj), "--json"], capture_output=True, text=True)
check(p_doc.returncode == 0, "soro doctor claude-code rc=0")
doc_json = json.loads(p_doc.stdout)
by_name = {c["name"]: c["ok"] for c in doc_json["checks"]}
check(by_name.get("soro_toml") and by_name.get("client_config") and by_name.get("client_hooks"), "doctor verifies soro.toml, .mcp.json, and hooks")

p_rest = subprocess.run([SORO, "restore", "claude-code", "--project-dir", str(proj)], capture_output=True, text=True)
check(p_rest.returncode == 0, "soro restore claude-code rc=0")
check((proj / ".mcp.json").read_text(encoding="utf-8") == orig_mcp, ".mcp.json restored byte-for-byte")
check((proj / ".claude" / "settings.json").read_text(encoding="utf-8") == orig_set, ".claude/settings.json restored byte-for-byte")
check(not (proj / "soro.toml").exists(), "created soro.toml removed on restore")

sys.exit(0 if ok else 1)
