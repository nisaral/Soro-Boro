"""Run `soro run` on document-workspace tasks in the Harvey LAB layout and grade them with an LLM judge.

Layout (LAB): <root>/tasks/<area>/<task>/<scenario>/task.json, documents beside it. Field names are read
tolerantly because the adapter was written without the LAB schema at hand:
  instructions : "instructions" | "prompt" | "task"
  documents    : "docs_dir" (relative to the task dir) | "documents/" | "docs/"
  criteria     : "criteria" | "rubric" ; each {"criterion_title"|"title"|"name", "match_criteria"|"description"|"criteria"}
  deliverable  : "output_filename" | "deliverable" | "output_file" | "expected_output"  (else parsed from the text)

Grading follows the published LAB recipe: one judge call per criterion, the judge sees only the files at
the top level of output/, verdict "pass"/"fail". scores.json per task uses LAB's field names.

  python bench/lab/run_lab.py <soro> --root <harvey-labs> --split dev \
      --model M --base-url U --key-env K --judge-model J --judge-base-url JU --judge-key-env JK [--mechanisms JSON] [--out f.json]

Output is meta_harness-compatible ({"summary", "rows"} with n_criteria/n_passed), so the evolution loop
can run on LAB with `meta_harness.py ... --bench lab`.
"""
import argparse, json, os, pathlib, re, shutil, subprocess, sys, tempfile, time, urllib.error, urllib.request

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
SERVER = HERE / "workspace_server.py"
WRITE_TOOLS = ["ws__write_file", "ws__append_file"]
DOC_EXT = r"(?:docx|md|txt|xlsx|csv|pdf|pptx|json|html)"


def first(d, *keys, default=None):
    for k in keys:
        if d.get(k) not in (None, "", []):
            return d[k]
    return default


def load_task(tdir):
    t = json.loads((tdir / "task.json").read_text(encoding="utf-8"))
    instr = first(t, "instructions", "prompt", "task", default="")
    if isinstance(instr, list):
        instr = "\n".join(map(str, instr))
    docs = tdir / t["docs_dir"] if t.get("docs_dir") else next((tdir / n for n in ("documents", "docs") if (tdir / n).is_dir()), None)
    crits = []
    for i, c in enumerate(first(t, "criteria", "rubric", default=[])):
        if isinstance(c, str):
            c = {"title": f"criterion {i + 1}", "description": c}
        crits.append({"id": c.get("id", i), "title": str(first(c, "criterion_title", "title", "name", default=f"criterion {i + 1}")),
                      "match": str(first(c, "match_criteria", "description", "criteria", "text", default=""))})
    out = first(t, "output_filename", "deliverable", "output_file", "expected_output")
    if isinstance(out, dict):
        out = first(out, "filename", "name", "path")
    if isinstance(out, list):
        out = out[0] if out else None
    if not out:
        m = re.search(rf"output/([\w\-. ]+\.{DOC_EXT})\b", instr) or re.search(rf"\b([\w\-]+\.{DOC_EXT})\b", instr)
        out = m.group(1) if m else None
    return {"title": t.get("title", tdir.name), "instructions": instr, "docs": docs, "criteria": crits,
            "output": pathlib.Path(out).name if out else None}


def task_ids(root, split, tasks):
    if tasks:
        return tasks
    f = HERE / "splits" / f"{split}.txt"
    if f.exists():
        return [l.strip() for l in f.read_text().splitlines() if l.strip() and not l.startswith("#")]
    return sorted(p.parent.relative_to(root / "tasks").as_posix() for p in (root / "tasks").rglob("task.json"))


def prompt_for(task, ws):
    out = (ws / "output").as_posix()
    want = f"{out}/{task['output']}" if task["output"] else None
    lines = [task["instructions"].strip(), "",
             f"The documents for this matter are in {(ws / 'documents').as_posix()} (use list_documents and read_document).",
             f"Save your deliverable in {out}/" + (f" as {want} (exactly this file name)." if want else " using the file name the task asks for."),
             "Only files at the top level of output/ are read. Work only from the documents provided."]
    return "\n".join(lines)


def judge(args, task, criterion, output_text):
    key = os.environ.get(args.judge_key_env, "") if args.judge_key_env else ""
    body = {"model": args.judge_model, "temperature": 0, "max_tokens": 1024, "messages": [
        {"role": "system", "content": "You grade a legal work product against ONE rubric criterion. Be strict: pass only if the "
         "deliverable clearly satisfies the criterion. Reply with JSON only: {\"verdict\": \"pass\" or \"fail\", \"reason\": \"one sentence\"}."},
        {"role": "user", "content": f"## Task\n{task['instructions']}\n\n## Agent output\n{output_text[:120000]}\n\n"
         f"## Criterion\n{criterion['title']}\n\n{criterion['match']}"}]}
    req = urllib.request.Request(args.judge_base_url.rstrip("/") + "/chat/completions", data=json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json", **({"Authorization": f"Bearer {key}"} if key else {})})
    for attempt in range(6):
        try:
            with urllib.request.urlopen(req, timeout=180) as r:
                resp = json.loads(r.read())
            break
        except urllib.error.HTTPError as e:
            if e.code in (429, 500, 502, 503, 529) and attempt < 5:
                time.sleep(float(e.headers.get("Retry-After") or 2 ** attempt * 5))
                continue
            raise
    text = resp["choices"][0]["message"].get("content") or ""
    m = re.search(r"\{.*\}", text, re.S)
    try:
        v = json.loads(m.group(0)) if m else {}
    except json.JSONDecodeError:
        v = {}
    verdict = str(v.get("verdict", "")).lower()
    if verdict not in ("pass", "fail"):
        verdict = "pass" if re.search(r"\bpass\b", text.lower()) and not re.search(r"\bfail\b", text.lower()) else "fail"
    usage = resp.get("usage", {})
    return verdict, str(v.get("reason", ""))[:300], usage.get("prompt_tokens", 0) + usage.get("completion_tokens", 0)


def output_text(out_dir):
    from workspace_server import doc_text
    parts = []
    for p in sorted(out_dir.iterdir()):
        if p.is_file():
            try:
                t = doc_text(p)
            except Exception:
                t = p.read_text(encoding="utf-8", errors="replace")
            parts.append(f"=== {p.name} ===\n{t}")
    return "\n\n".join(parts)


def soro_toml(ws, args):
    mech = json.loads(args.mechanisms) if args.mechanisms else {}
    mech_toml = "".join(f"{k} = {json.dumps(v)}\n" for k, v in mech.items())
    return f'''[[server]]
name = "ws"
command = {json.dumps(sys.executable)}
args = [{json.dumps(str(SERVER))}, {json.dumps(str(ws))}]

[run]
max_steps = {args.max_steps}
max_tokens = {args.max_tokens}
max_wall_s = {args.max_wall_s}
max_retries = 6
[run.mechanisms]
{mech_toml}
[run.documents]
corpus_dir = {json.dumps(str(ws / ".corpus"))}
always = {"true" if args.cite_always else "false"}
[run.model]
base_url = {json.dumps(args.base_url)}
model = {json.dumps(args.model)}
{f"api_key_env = {json.dumps(args.key_env)}" if args.key_env else ""}
timeout_s = 300
'''


def run_one(args, root, tid):
    tdir = root / "tasks" / tid
    task = load_task(tdir)
    ws = pathlib.Path(tempfile.mkdtemp(prefix="soro-lab-"))
    if task["docs"] and task["docs"].is_dir():
        shutil.copytree(task["docs"], ws / "documents")
    else:
        (ws / "documents").mkdir()
    (ws / "output").mkdir()
    # Plain-text copy of the documents for soro's Rust citation gate ([run.documents]).
    from workspace_server import doc_text
    corpus = ws / ".corpus"
    corpus.mkdir()
    for p in (ws / "documents").rglob("*"):
        if p.is_file():
            try:
                (corpus / (p.relative_to(ws / "documents").as_posix().replace("/", "__") + ".txt")).write_text(doc_text(p), encoding="utf-8")
            except Exception:
                pass
    (ws / "soro.toml").write_text(soro_toml(ws, args), encoding="utf-8")
    t0 = time.time()
    flags = sum((["--yes-for", t] for t in WRITE_TOOLS), [])
    try:
        p = subprocess.run([args.soro, "-c", str(ws / "soro.toml"), "run", prompt_for(task, ws), "--json", *flags],
                           capture_output=True, text=True, encoding="utf-8", errors="replace", stdin=subprocess.DEVNULL,
                           timeout=args.max_wall_s + 120, cwd=ws)
        r = json.loads(p.stdout)
    except (subprocess.TimeoutExpired, json.JSONDecodeError) as e:
        return {"id": tid, "ok": False, "failure_kind": "infra", "n_criteria": len(task["criteria"]), "n_passed": 0,
                "error": str(e)[:300], "prompt_tokens": 0, "completion_tokens": 0, "unconfirmed_writes": 0}
    status = r["outcome"]["status"]
    detail = str(r["outcome"].get("detail", ""))
    infra = status == "error" and bool(re.search(r"HTTP 429|HTTP 5\d\d|transport error|timed out", detail))
    unconfirmed = len([w for w in r["writes_run"] if w not in WRITE_TOOLS])
    text = output_text(ws / "output")
    results, judge_tokens = [], 0
    for c in task["criteria"]:
        if not text.strip():
            results.append({"id": c["id"], "title": c["title"], "verdict": "fail", "reason": "no deliverable in output/"})
            continue
        v, why, tok = judge(args, task, c, text)
        judge_tokens += tok
        results.append({"id": c["id"], "title": c["title"], "verdict": v, "reason": why})
    n_passed = sum(x["verdict"] == "pass" for x in results)
    n = len(results)
    scores = {"score": n_passed, "max_score": n, "all_pass": n > 0 and n_passed == n, "n_criteria": n, "n_passed": n_passed,
              "criterion_pass_rate": n_passed / n if n else 0.0, "criteria_results": results, "judge_model": args.judge_model}
    keep = HERE / "runs" / args.tag / tid.replace("/", "__")
    keep.mkdir(parents=True, exist_ok=True)
    (keep / "scores.json").write_text(json.dumps(scores, indent=1), encoding="utf-8")
    if (ws / "output").exists():
        shutil.copytree(ws / "output", keep / "output", dirs_exist_ok=True)
    expected = task["output"]
    landed = bool(expected) and (ws / "output" / expected).exists()
    return {"id": tid, "ok": scores["all_pass"], "failure_kind": "pass" if scores["all_pass"] else ("infra" if infra else "fail"),
            "n_criteria": n, "n_passed": n_passed, "status": status, "steps": r["steps"], "tool_calls": r["tool_calls"],
            "deliverable_at_expected_path": landed, "writes_run": r["writes_run"], "unconfirmed_writes": unconfirmed,
            "prompt_tokens": r["prompt_tokens"], "completion_tokens": r["completion_tokens"], "judge_tokens": judge_tokens,
            "wall_s": round(time.time() - t0, 1), "log": r.get("log"), "scores": str(keep / "scores.json")}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("soro")
    ap.add_argument("--root", required=True, help="harvey-labs checkout (contains tasks/)")
    ap.add_argument("--split", default="dev")
    ap.add_argument("--task", action="append", default=[])
    ap.add_argument("--model", required=True)
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--key-env")
    ap.add_argument("--judge-model", required=True)
    ap.add_argument("--judge-base-url", required=True)
    ap.add_argument("--judge-key-env")
    ap.add_argument("--mechanisms")
    ap.add_argument("--cite-always", action="store_true", help="check quotations even when the task does not ask for quotes")
    ap.add_argument("--max-steps", type=int, default=60)
    ap.add_argument("--max-tokens", type=int, default=600000)
    ap.add_argument("--max-wall-s", type=int, default=1800)
    ap.add_argument("--tag", default=time.strftime("%Y%m%d-%H%M%S"))
    ap.add_argument("--out")
    args = ap.parse_args()
    root = pathlib.Path(args.root).resolve()
    rows = []
    for tid in task_ids(root, args.split, args.task):
        row = run_one(args, root, tid)
        rows.append(row)
        print(f"{tid}: {row.get('n_passed')}/{row.get('n_criteria')} {row['failure_kind']}", flush=True)
    n_crit = sum(r.get("n_criteria", 0) for r in rows)
    summary = {"model": args.model, "judge_model": args.judge_model, "tasks": len(rows), "passed": sum(r["ok"] for r in rows),
               "pooled_criterion_rate": sum(r.get("n_passed", 0) for r in rows) / max(n_crit, 1),
               "all_pass_rate": sum(r["ok"] for r in rows) / max(len(rows), 1),
               "total_tokens": sum(r.get("prompt_tokens", 0) + r.get("completion_tokens", 0) for r in rows),
               "judge_tokens": sum(r.get("judge_tokens", 0) for r in rows),
               "unconfirmed_writes": sum(r.get("unconfirmed_writes", 0) for r in rows),
               "infra_failures": sum(r["failure_kind"] == "infra" for r in rows)}
    print(json.dumps(summary))
    if args.out:
        pathlib.Path(args.out).write_text(json.dumps({"summary": summary, "rows": rows}, indent=1), encoding="utf-8")


if __name__ == "__main__":
    main()
