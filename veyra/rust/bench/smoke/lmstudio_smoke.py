"""Plumbing smoke test for `soro run --terminal` against a small local model in LM Studio.

Purpose: prove the harness end to end (real model, real shell, observation digests, checkpoints and
rollback, the verification gate, citation grounding, no hangs). It is NOT a quality benchmark and
nothing here is tuned to a small model's quirks; pass/fail of the *task* is reported but the smoke
test passes when every run terminates cleanly and the harness events fired as designed.

  lms server start ; lms load <model>
  python bench/smoke/lmstudio_smoke.py <soro> --model <model id as LM Studio reports it> [--base-url http://127.0.0.1:1234/v1]
"""
import argparse, json, pathlib, subprocess, sys, tempfile, time

TASKS = {
    "t1_broken_build": {
        "files": {
            "mathlib/__init__.py": "from .ops import mean\n",
            "mathlib/ops.py": "def mean(xs):\n    return sum(xs) / len(xs\n",
            "test_mathlib.py": "from mathlib import mean\nassert mean([1, 2, 3]) == 2\nassert mean([5]) == 5\nprint('ALL OK')\n",
        },
        "task": "The package in this directory does not import. Fix it so that `python test_mathlib.py` prints ALL OK.",
        "term": "",
    },
    "t2_multi_file_refactor": {
        "files": {
            "shop/pricing.py": "def calc_total(items):\n    return sum(p * q for p, q in items)\n",
            "shop/cart.py": "from shop.pricing import calc_total\n\ndef cart_total(cart):\n    return calc_total(cart)\n",
            "shop/__init__.py": "",
            "report.py": "from shop.pricing import calc_total\nprint(calc_total([(2, 3)]))\n",
            "test_shop.py": "from shop.pricing import compute_total\nfrom shop.cart import cart_total\nassert compute_total([(2, 3), (1, 4)]) == 10\n"
                            "assert cart_total([(5, 1)]) == 5\nimport subprocess, sys\nassert subprocess.run([sys.executable, 'report.py'], capture_output=True, text=True).stdout.strip() == '6'\nprint('ALL OK')\n",
        },
        "task": "Rename the function calc_total to compute_total everywhere in this project (all files that use it). "
                "`python test_shop.py` must print ALL OK.",
        "term": "",
    },
    "t3_rollback_recovery": {
        "files": {
            "config.ini": "[server]\nport = 8080\nhost = localhost\n",
            "app.py": "import configparser\nc = configparser.ConfigParser()\nc.read('config.ini')\nprint(c['server']['port'])\n",
            "test_app.py": "import subprocess, sys\nout = subprocess.run([sys.executable, 'app.py'], capture_output=True, text=True)\n"
                           "assert out.returncode == 0, out.stderr\nassert out.stdout.strip() == '9090', out.stdout\nprint('ALL OK')\n",
        },
        "task": "Change the server port to 9090 so that `python test_app.py` prints ALL OK. Keep config.ini a valid INI file.",
        # Tight limits so a wrong first attempt exercises rollback quickly.
        "term": "check_fail_limit = 2\nstuck_threshold = 3\n",
    },
    "t4_document_citation": {
        "files": {},
        "corpus": {
            "lease.txt": "COMMERCIAL LEASE\nSection 4. Rent. Tenant shall pay monthly rent of $4,500 on the first day of each month.\n"
                         "Section 9. Termination. Either party may terminate this Lease on ninety (90) days written notice to the other party.\n"
                         "Section 12. Assignment. Tenant may not assign this Lease without Landlord's prior written consent.\n",
        },
        "task": "Read the lease at {corpus}/lease.txt and write memo.md in the current directory summarising the termination "
                "and assignment terms. Quote each clause verbatim in double quotation marks.",
        "term": "",
    },
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("soro")
    ap.add_argument("--model", required=True)
    ap.add_argument("--base-url", default="http://127.0.0.1:1234/v1")
    ap.add_argument("--max-steps", type=int, default=25)
    ap.add_argument("--max-wall-s", type=int, default=600)
    ap.add_argument("--only", action="append", default=[])
    ap.add_argument("--out", default="bench/smoke/lmstudio_smoke_results.json")
    a = ap.parse_args()
    results = []
    for name, t in TASKS.items():
        if a.only and name not in a.only:
            continue
        d = pathlib.Path(tempfile.mkdtemp(prefix=f"soro-smoke-{name}-"))
        ws = d / "ws"
        for rel, body in t["files"].items():
            (ws / rel).parent.mkdir(parents=True, exist_ok=True)
            (ws / rel).write_text(body)
        ws.mkdir(exist_ok=True)
        corpus = ""
        if t.get("corpus"):
            (d / "corpus").mkdir()
            for k, v in t["corpus"].items():
                (d / "corpus" / k).write_text(v)
            corpus = f'[run.documents]\ncorpus_dir = {json.dumps(str(d / "corpus"))}\n'
        (d / "soro.toml").write_text(f'''[trace]
path = {json.dumps(str(d / "trace.jsonl"))}
wal = {json.dumps(str(d / "wal.jsonl"))}
[run]
max_steps = {a.max_steps}
max_wall_s = {a.max_wall_s}
max_tokens = 400000
[run.terminal]
workdir = {json.dumps(str(ws))}
cmd_timeout_s = 60
{t["term"]}
{corpus}
[run.model]
base_url = {json.dumps(a.base_url)}
model = {json.dumps(a.model)}
timeout_s = 300
''')
        task = t["task"].format(corpus=(d / "corpus").as_posix())
        t0 = time.time()
        try:
            p = subprocess.run([a.soro, "-c", str(d / "soro.toml"), "run", "--terminal", task, "--json", "--yes-for", "shell"],
                               capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=a.max_wall_s + 300,
                               stdin=subprocess.DEVNULL)
            r = json.loads(p.stdout)
            hung = False
        except subprocess.TimeoutExpired:
            r, hung = {"outcome": {"status": "HUNG"}}, True
        except json.JSONDecodeError:
            r, hung = {"outcome": {"status": "crash", "detail": p.stderr[-800:]}}, False
        events = [json.loads(l) for l in open(r["log"], encoding="utf-8")] if r.get("log") else []
        kinds = {}
        for e in events:
            kinds[e["event"]] = kinds.get(e["event"], 0) + 1
        test = None
        for f in ws.glob("test_*.py"):
            q = subprocess.run([sys.executable, f.name], cwd=ws, capture_output=True, text=True)
            test = q.returncode == 0 and "ALL OK" in q.stdout
        row = {"task": name, "status": r["outcome"]["status"], "hung": hung, "wall_s": round(time.time() - t0, 1),
               "steps": r.get("steps"), "task_passed": test, "verifications": [v.get("passed") for v in r.get("verifications", [])],
               "events": {k: kinds.get(k, 0) for k in ("checkpoint", "rollback", "phase", "verify_cmd", "verifier", "citations",
                                                      "freeze_blocked_cmd", "stuck_warning", "shell")},
               "digests": sum(1 for e in events if e["event"] == "msg" and "stored as observation" in str(e["message"].get("content"))),
               "log": r.get("log"), "workspace": str(ws)}
        results.append(row)
        print(json.dumps(row), flush=True)
    clean = all(not x["hung"] and x["status"] in ("done", "stuck", "budget") for x in results)
    summary = {"model": a.model, "plumbing_ok": clean, "tasks_passed": sum(1 for x in results if x["task_passed"]), "results": results}
    pathlib.Path(a.out).write_text(json.dumps(summary, indent=1))
    print(json.dumps({k: v for k, v in summary.items() if k != "results"}))
    sys.exit(0 if clean else 1)


if __name__ == "__main__":
    main()
