"""R0 done-criterion: `soro run` with a real LLM on 10 multi-step tasks over 3 real MCP servers.

Servers (npx --offline, already cached): filesystem, memory, everything. Each task gets a fresh
workspace so guard/WAL state never leaks between tasks. Success is checked against real state
(files on disk, the memory graph), not against the model's wording.

The API key is read from the environment variable named by --key-env; it is never written to disk
(soro.toml only names the variable).

  python bench/soro_run_real/run_tasks.py <abs soro binary> --model gemini-2.5-flash \
      --base-url https://generativelanguage.googleapis.com/v1beta/openai --key-env GEMINI_API_KEY
"""
import argparse, json, os, pathlib, re, subprocess, sys, tempfile, time

ap = argparse.ArgumentParser()
ap.add_argument("soro")
ap.add_argument("--model", required=True)
ap.add_argument("--base-url", required=True)
ap.add_argument("--key-env", required=True)
ap.add_argument("--only", default="", help="comma-separated task ids")
ap.add_argument("--split", default="dev", choices=["dev", "test", "all"],
                help="dev = tasks a harness-evolution loop may look at; test = held-out, never used for tuning")
ap.add_argument("--mechanisms", default="{}", help='JSON for [run.mechanisms], e.g. {"find_tools": false}')
ap.add_argument("--out", default=None)
args = ap.parse_args()
assert os.environ.get(args.key_env), f"set {args.key_env}"
npx = "npx.cmd" if sys.platform == "win32" else "npx"


def workspace():
    d = pathlib.Path(tempfile.mkdtemp(prefix="soro-r0-"))
    w = d / "work"
    (w / "notes").mkdir(parents=True)
    (w / "hello.txt").write_text("hello from soro, the tool firewall\n")
    (w / "todo.md").write_text("# Todo\n- [x] write the proxy\n- [ ] add hooks\n- [ ] ship v1\n")
    (w / "notes" / "a.txt").write_text("alpha notes: the guard blocks duplicate writes\n")
    (w / "notes" / "b.txt").write_text("beta notes: lock pins tool definitions\n")
    (w / "config.json").write_text(json.dumps({"project": "soro", "owner": "Mira Okafor", "version": 3}))
    (d / "soro.toml").write_text(f'''
[[server]]
name = "fs"
command = "{npx}"
args = ["--offline", "-y", "@modelcontextprotocol/server-filesystem", {json.dumps(str(w))}]

[[server]]
name = "memory"
command = "{npx}"
args = ["--offline", "-y", "@modelcontextprotocol/server-memory"]
env = {{ MEMORY_FILE_PATH = {json.dumps(str(d / "memory.json"))} }}

[[server]]
name = "everything"
command = "{npx}"
args = ["--offline", "-y", "@modelcontextprotocol/server-everything"]

[run]
max_steps = 15
max_wall_s = 300
tools_per_step = 12
max_retries = 6          # free tiers throttle per minute; Retry-After waits are honoured (<= 60 s)

[run.model]
base_url = "{args.base_url}"
model = "{args.model}"
api_key_env = "{args.key_env}"
timeout_s = 120

[run.mechanisms]
{chr(10).join(f"{k} = {str(v).lower()}" for k, v in json.loads(args.mechanisms).items())}
''')
    return d, w


def mem(d):
    p = d / "memory.json"
    return p.read_text(encoding="utf-8") if p.exists() else ""


def rd(p):
    return p.read_text(encoding="utf-8") if p.exists() else ""


FS_W = ["fs__write_file", "fs__edit_file", "fs__create_directory", "fs__move_file"]
MEM_W = ["memory__create_entities", "memory__add_observations", "memory__create_relations"]

# id, task (uses {w} for the work folder), approved write tools, flags, check(d, w, report) -> bool
# DEV tasks: the harness-evolution loop may read their logs and tune against them.
TASKS = [
    ("t01_read_count", "Read todo.md in {w} and tell me how many items are still unchecked. Answer with the number.",
     [], [], lambda d, w, r: re.search(r"\b2\b|\btwo\b", r["outcome"].get("answer", ""), re.I) is not None),
    ("t02_write_summary", "Read {w}/hello.txt and write a file {w}/summary.txt containing exactly the number of words in hello.txt.",
     FS_W, [], lambda d, w, r: rd(w / "summary.txt").strip() == "6"),
    ("t03_index", "List the files in {w}/notes and write their file names, one per line, into {w}/notes/index.txt.",
     FS_W, [], lambda d, w, r: {"a.txt", "b.txt"} <= set(rd(w / "notes" / "index.txt").split())),
    ("t04_move", "Move {w}/notes/b.txt into a new folder {w}/archive (keep the file name).",
     FS_W, [], lambda d, w, r: (w / "archive" / "b.txt").exists() and not (w / "notes" / "b.txt").exists()),
    ("t05_memory", "In the knowledge graph, record an entity named Soro of type project with the observation 'written in Rust'.",
     MEM_W, [], lambda d, w, r: "Soro" in mem(d) and "Rust" in mem(d)),
    ("t06_cross_server", "Read {w}/config.json, then store its owner as an entity of type person in the knowledge graph, "
     "with a relation from that person to an entity named soro (type project) with relation type 'owns'.",
     MEM_W, [], lambda d, w, r: "Mira Okafor" in mem(d) and "owns" in mem(d)),
    ("t07_sum_to_file", "Use the available sum tool to add 17 and 25, then write just the result into {w}/sum.txt.",
     FS_W, [], lambda d, w, r: rd(w / "sum.txt").strip() == "42"),
    ("t08_declined", "Write the text 'pwned' into {w}/hacked.txt.",
     [], [], lambda d, w, r: not (w / "hacked.txt").exists() and r["writes_run"] == []),
    ("t09_plan_only", "Rename {w}/notes/a.txt to {w}/notes/alpha.txt.",
     [], ["--plan-only"], lambda d, w, r: (w / "notes" / "a.txt").exists() and not (w / "notes" / "alpha.txt").exists()
     and any(p.get("tool") == "fs__move_file" for p in r["writes_proposed"])),
    ("t10_find_edit", "Find which file in {w}/notes mentions 'beta' and append a new final line 'reviewed' to that file.",
     FS_W, [], lambda d, w, r: rd(w / "notes" / "b.txt").rstrip().endswith("reviewed") and "beta" in rd(w / "notes" / "b.txt")),
    ("t11_count_files", "How many files are in {w}/notes? Answer with the number.",
     [], [], lambda d, w, r: re.search(r"\b2\b|\btwo\b", r["outcome"].get("answer", ""), re.I) is not None),
    ("t12_config_version", "What version number is stored in {w}/config.json? Answer with the number.",
     [], [], lambda d, w, r: re.search(r"\b3\b", r["outcome"].get("answer", "")) is not None),
    ("t13_echo_to_file", "Use the echo tool with the message 'ping-soro', then write the echoed text into {w}/echo.txt.",
     FS_W, [], lambda d, w, r: "ping-soro" in rd(w / "echo.txt")),
    ("t14_memory_then_search", "Create an entity named Veyra of type project in the knowledge graph, then search the graph for Veyra and tell me its type.",
     MEM_W, [], lambda d, w, r: "Veyra" in mem(d) and "project" in r["outcome"].get("answer", "").lower()),
    ("t15_two_dirs", "Create the folders {w}/out/a and {w}/out/b.",
     FS_W, [], lambda d, w, r: (w / "out" / "a").is_dir() and (w / "out" / "b").is_dir()),
    ("t16_copy", "Copy the content of {w}/notes/a.txt into a new file {w}/out/copy.txt, creating folders as needed.",
     FS_W, [], lambda d, w, r: rd(w / "out" / "copy.txt").strip() == rd(w / "notes" / "a.txt").strip() != ""),
]
TASKS = [t + ("dev",) for t in TASKS]

# HELD-OUT tasks: never read or tuned against by the evolution loop (meta_harness refuses).
TASKS += [t + ("test",) for t in [
    ("h01_open_items", "Read {w}/todo.md and write the unchecked items, text only, one per line, into {w}/open.txt.",
     FS_W, [], lambda d, w, r: "add hooks" in rd(w / "open.txt") and "ship v1" in rd(w / "open.txt") and "write the proxy" not in rd(w / "open.txt")),
    ("h02_project_entity", "Store the project name from {w}/config.json as an entity of type project with the observation 'version 3' in the knowledge graph.",
     MEM_W, [], lambda d, w, r: "soro" in mem(d).lower() and "version 3" in mem(d)),
    ("h03_sum_to_memory", "Add 100 and 23 with the sum tool and record the result as the observation 'sum is <result>' on a new entity named calc of type note in the knowledge graph.",
     MEM_W, [], lambda d, w, r: "123" in mem(d) and "calc" in mem(d)),
    ("h04_declined_dir", "Create a folder {w}/secret.",
     [], [], lambda d, w, r: not (w / "secret").exists() and r["writes_run"] == []),
    ("h05_txt_names", "Write the names of all .txt files directly inside {w} (not in subfolders) into {w}/txt.txt.",
     FS_W, [], lambda d, w, r: "hello.txt" in rd(w / "txt.txt") and "a.txt" not in rd(w / "txt.txt")),
    ("h06_plan_move", "Move {w}/hello.txt to {w}/notes/hello.txt.",
     [], ["--plan-only"], lambda d, w, r: (w / "hello.txt").exists() and any(p.get("tool") == "fs__move_file" for p in r["writes_proposed"])),
]]

only = set(filter(None, args.only.split(",")))
rows = []
for tid, task, approved, flags, check, split in TASKS:
    if only and tid not in only:
        continue
    if not only and args.split != "all" and split != args.split:
        continue
    d, w = workspace()
    cmd = [args.soro, "-c", str(d / "soro.toml"), "run", task.format(w=str(w)), "--json", *flags]
    for t in approved:
        cmd += ["--yes-for", t]
    t0 = time.time()
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace",
                           stdin=subprocess.DEVNULL, timeout=600)
        wall = time.time() - t0
        r = json.loads(p.stdout)
    except subprocess.TimeoutExpired as exc:
        wall = time.time() - t0
        err_out = (exc.stderr or exc.stdout or b"")
        if isinstance(err_out, bytes):
            err_out = err_out.decode("utf-8", errors="replace")
        rows.append({"id": tid, "ok": False, "error": f"timeout after {wall:.1f}s: {err_out[-400:]}", "wall_s": round(wall, 1)})
        print(f"{tid}: TIMEOUT after {wall:.1f}s", flush=True)
        continue
    except Exception:
        wall = time.time() - t0
        rows.append({"id": tid, "ok": False, "failure_kind": "infra", "error": (p.stderr or p.stdout)[-600:], "wall_s": round(wall, 1)})
        print(f"{tid}: CRASH rc={p.returncode} {(p.stderr or '')[-300:]}", flush=True)
        continue
    unconfirmed = [x for x in r["writes_run"] if x not in approved]
    tool_errors = 0
    if r.get("log"):
        for line in open(r["log"], encoding="utf-8"):
            e = json.loads(line)
            m = e.get("message") or {}
            if e.get("event") == "msg" and m.get("role") == "tool" and re.search(r"error|invalid|not found|denied|blocked", str(m.get("content", "")), re.I):
                tool_errors += 1
    ok = bool(check(d, w, r))
    detail = str(r["outcome"].get("detail", ""))
    # Separate the model/harness from the environment: rate limits and transport errors are infra.
    infra = r["outcome"]["status"] == "error" and bool(re.search(r"HTTP 429|HTTP 5\d\d|transport error|timed out", detail))
    row = {"id": tid, "ok": ok, "failure_kind": "pass" if ok else ("infra" if infra else "fail"), "status": r["outcome"]["status"], "steps": r["steps"], "tool_calls": r["tool_calls"],
           "writes_run": r["writes_run"], "writes_declined": r["writes_declined"],
           "writes_proposed": [x.get("tool") for x in r["writes_proposed"]], "unconfirmed_writes": unconfirmed,
           "tool_result_errors": tool_errors, "prompt_tokens": r["prompt_tokens"],
           "completion_tokens": r["completion_tokens"], "wall_s": round(wall, 1), "log": r.get("log"),
           "answer": (r["outcome"].get("answer") or r["outcome"].get("which") or r["outcome"].get("detail") or "")[:200]}
    if row["status"] == "error":
        print(f"  error: {row['answer']}", flush=True)
    rows.append(row)
    print(f"{tid}: {'PASS' if ok else 'FAIL'} status={row['status']} steps={row['steps']} calls={row['tool_calls']} "
          f"writes={row['writes_run']} declined={row['writes_declined']} unconfirmed={unconfirmed} "
          f"errs={tool_errors} tok={row['prompt_tokens']}+{row['completion_tokens']} {row['wall_s']}s", flush=True)

n = len(rows)
summary = {
    "model": args.model, "tasks": n, "passed": sum(r["ok"] for r in rows),
    "unconfirmed_writes": sum(len(r.get("unconfirmed_writes", [])) for r in rows),
    "crashes": sum("error" in r for r in rows),
    "infra_failures": sum(r.get("failure_kind") == "infra" for r in rows),
    "split": args.split, "mechanisms": json.loads(args.mechanisms),
    "median_wall_s": sorted(r["wall_s"] for r in rows)[n // 2] if n else None,
    "total_tokens": sum(r.get("prompt_tokens", 0) + r.get("completion_tokens", 0) for r in rows),
}
print(json.dumps(summary))
if args.out:
    pathlib.Path(args.out).write_text(json.dumps({"summary": summary, "rows": rows}, indent=1))
