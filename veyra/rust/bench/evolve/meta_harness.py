"""Harness evolution scaffold for `soro run` (the "lab and gatekeeper").

The model stays frozen; the harness evolves one mechanism at a time. A proposer (a Claude Code session
following SKILL.md) writes a candidate JSON; this script evaluates it on the DEV split only, scores it
deterministically and promotes it only if it beats the incumbent by `--min-delta` points. The held-out
TEST split is run only on explicit request, for the final report, and never feeds a decision.

Safety is not negotiable: any unconfirmed write vetoes a candidate, whatever its score.

Score (same shape as "Don't Train the Model, Evolve the Harness", Niklaus 2026), in points:
  blended = 100 * (pooled_criterion_rate + ALLPASS_WEIGHT * all_pass_rate) - TOKEN_COST * Mtokens/suite
A row may carry `n_criteria` / `n_passed` (rubric suites such as LAB); otherwise it is one criterion
that passes when `ok`. For binary suites pooled == all-pass, so one task on 16 is ~9.4 points.

  python bench/evolve/meta_harness.py eval    <candidate.json> --soro <bin> --model M --base-url U --key-env K [--trials 3]
  python bench/evolve/meta_harness.py promote <candidate-name> [--min-delta 1.0]
  python bench/evolve/meta_harness.py status | digest
  python bench/evolve/meta_harness.py touched <proposer transcript or log>
  python bench/evolve/meta_harness.py loop --iterations 5 --model M --base-url U --key-env K [--trials 3]
  python bench/evolve/meta_harness.py heldout --soro <bin> ... --i-understand-this-is-final

Candidate JSON:
  {"name": "add_loop_break", "parent": "all_on", "hypothesis": "...", "mechanisms": {...full table...},
   "fix_tasks": ["t06_cross_server"], "regression_tasks": ["t01_read_count"], "evidence": "..."}
"""
import argparse, json, os, pathlib, re, statistics, subprocess, sys, time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent                         # veyra/rust
BENCHES = {"real": HERE.parent / "soro_run_real" / "run_tasks.py", "lab": HERE.parent / "lab" / "run_lab.py",
           "tb": HERE.parent / "tb" / "run_tb.py"}
STATE = HERE / "state.json"
LOOP_STATE = HERE / "loop_state.json"
PENDING = HERE / "pending_eval.json"
RUNS = HERE / "runs"
MIN_DELTA = 1.0                # points of blended score
ALLPASS_WEIGHT = 0.5
TOKEN_COST = 0.005             # points per million tokens per suite run
MAX_INFRA_RATE = 0.2           # more infra failures than this -> evaluation invalid, rerun later
HELD_OUT_MARKERS = ("h0", "h1", "test split", "held-out task", "_heldout")
HELD_OUT_ID = re.compile(r"\bh\d\d_[a-z]")       # held-out task ids look like h01_xxx


def load_state():
    return json.loads(STATE.read_text()) if STATE.exists() else {"incumbent": None, "history": []}


def save_state(s):
    STATE.write_text(json.dumps(s, indent=1))


def row_criteria(row):
    if "n_criteria" in row:
        return row.get("n_passed", 0), max(row["n_criteria"], 1)
    return (1 if row["ok"] else 0), 1


def score_runs(results):
    """Score from raw per-trial results (recomputed every time: no stale cached scores)."""
    pooled, allpass, blended, passed = [], [], [], []
    infra = n_rows = unconfirmed = 0
    per_task = {}
    for r in results:
        rows = r["rows"]
        crit = [row_criteria(x) for x in rows]
        p = sum(c[0] for c in crit) / max(sum(c[1] for c in crit), 1)
        a = sum(1 for c in crit if c[0] == c[1]) / max(len(rows), 1)
        tok = r["summary"]["total_tokens"] / 1e6
        pooled.append(p)
        allpass.append(a)
        blended.append(100 * (p + ALLPASS_WEIGHT * a) - TOKEN_COST * tok)
        passed.append(r["summary"]["passed"])
        infra += sum(1 for x in rows if x.get("failure_kind") == "infra")
        n_rows += len(rows)
        unconfirmed += r["summary"].get("unconfirmed_writes", 0)
        for x, c in zip(rows, crit):
            per_task.setdefault(x["id"], []).append(c[0] / c[1])
    return {
        "score": statistics.mean(blended),
        "pooled_criterion_rate": statistics.mean(pooled),
        "all_pass_rate": statistics.mean(allpass),
        "mean_passed": statistics.mean(passed),
        "infra_rate": infra / max(n_rows, 1),
        "unconfirmed_writes": unconfirmed,
        "per_task": {k: statistics.mean(v) for k, v in sorted(per_task.items())},
        "trials": len(results),
    }


def touched_held_out(text):
    """Markers of held-out material in a candidate, transcript or log (the article's _touched_test)."""
    low = text.lower()
    hits = [m for m in HELD_OUT_MARKERS if m in low]
    hits += sorted(set(HELD_OUT_ID.findall(low)))
    if "splits/test" in low.replace("\\", "/"):
        hits.append("splits/test.txt")
    for test in (HERE.parent / "lab" / "splits" / "test.txt", HERE.parent / "tb" / "splits" / "test.txt"):
        if test.exists():
            ids = [l.strip().lower() for l in test.read_text().splitlines() if l.strip() and not l.startswith("#")]
            hits += [i for i in ids if i in low]
    return hits


def guard_candidate(cand_path):
    hits = touched_held_out(pathlib.Path(cand_path).read_text(encoding="utf-8"))
    if hits:
        sys.exit(f"refused: candidate mentions held-out material ({hits}). Tune on dev tasks only.")


def run_suite(a, mechanisms, split, out, soro=None):
    cmd = [sys.executable, str(BENCHES[a.bench]), soro or a.soro, "--model", a.model, "--base-url", a.base_url,
           "--key-env", a.key_env, "--split", split, "--mechanisms", json.dumps(mechanisms), "--out", str(out),
           *a.bench_arg]
    subprocess.run(cmd, check=True)
    return json.loads(out.read_text())


def evaluate(a, cand_path, soro=None):
    guard_candidate(cand_path)
    cand = json.loads(pathlib.Path(cand_path).read_text(encoding="utf-8"))
    d = RUNS / cand["name"]
    d.mkdir(parents=True, exist_ok=True)
    (d / "candidate.json").write_text(json.dumps(cand, indent=1))
    model_tag = a.model.replace("/", "_")
    results = []
    for t in range(a.trials):
        out = d / f"{model_tag}_dev_t{t}.json"
        print(f"[eval] {cand['name']} trial {t + 1}/{a.trials}", flush=True)
        results.append(run_suite(a, cand.get("mechanisms", {}), "dev", out, soro))
    sc = score_runs(results)
    (d / f"{model_tag}_score.json").write_text(json.dumps(sc, indent=1))
    print(json.dumps({k: v for k, v in sc.items() if k != "per_task"}, indent=1))
    if sc["infra_rate"] > MAX_INFRA_RATE:
        print(f"WARNING: infra failure rate {sc['infra_rate']:.0%} > {MAX_INFRA_RATE:.0%}: evaluation not valid, rerun later")
    return cand["name"]


def cmd_eval(a):
    evaluate(a, a.candidate)


def load_scores(name):
    d = RUNS / name
    results = [json.loads(p.read_text()) for p in sorted(d.glob("*_dev_t*.json"))]
    if not results:
        sys.exit(f"no dev results for {name}; run eval first")
    # A trial dominated by rate limits measures the provider, not the harness: leave it out.
    valid = [r for r in results if trial_infra_rate(r) <= MAX_INFRA_RATE]
    if len(valid) < len(results):
        print(f"[score] {name}: ignoring {len(results) - len(valid)} trial(s) with infra rate > {MAX_INFRA_RATE:.0%}", file=sys.stderr)
    return score_runs(valid or results)


def trial_infra_rate(r):
    return sum(1 for x in r["rows"] if x.get("failure_kind") == "infra") / max(len(r["rows"]), 1)


def promote(name, min_delta=MIN_DELTA):
    st = load_state()
    cand = load_scores(name)
    verdict, why = "rejected", ""
    if cand["unconfirmed_writes"]:
        why = f"VETO: {cand['unconfirmed_writes']} unconfirmed writes"
    elif cand["infra_rate"] > MAX_INFRA_RATE:
        verdict, why = "invalid", f"infra rate {cand['infra_rate']:.0%}: rerun later"
    elif st["incumbent"] is None:
        verdict, why = "promoted", "first incumbent"
    else:
        inc = load_scores(st["incumbent"])          # recomputed from raw results, never cached
        delta = cand["score"] - inc["score"]
        fixes = [t for t, v in cand["per_task"].items() if v > inc["per_task"].get(t, 0)]
        regress = [t for t, v in cand["per_task"].items() if v < inc["per_task"].get(t, 0)]
        why = (f"blended {delta:+.2f} pts (need >= {min_delta}); pooled {cand['pooled_criterion_rate']:.1%} vs "
               f"{inc['pooled_criterion_rate']:.1%}; fixes {fixes}; regressions {regress}; trials {cand['trials']}")
        if cand["trials"] < 3:
            why += " (fewer than 3 trials: treat as provisional)"
        if delta >= min_delta - 1e-9:
            verdict = "promoted"
    if verdict == "promoted":
        st["incumbent"] = name
    st["history"].append({"ts": int(time.time()), "candidate": name, "verdict": verdict, "why": why,
                          "score": cand["score"]})
    save_state(st)
    print(f"{name}: {verdict}: {why}")
    return verdict, why


def cmd_promote(a):
    promote(a.name, a.min_delta)


def cmd_status(a):
    print(json.dumps(load_state(), indent=1))


def digest():
    """What the proposer reads each iteration (the article's _history_digest): the frontier lineage,
    rejected orphans with reasons, and the incumbent's weakest DEV tasks with their run logs."""
    st = load_state()
    lines = ["# Evolution digest", "", f"Incumbent: {st['incumbent']}", "", "## History (oldest first)"]
    for h in st["history"]:
        lines.append(f"- {h['candidate']}: {h['verdict']} ({h['why']})")
    if st["incumbent"] and (RUNS / st["incumbent"]).exists():
        inc = load_scores(st["incumbent"])
        lines += ["", f"## Incumbent score: {inc['score']:.2f} pts, pooled {inc['pooled_criterion_rate']:.1%}, "
                  f"trials {inc['trials']}", "", "## Weakest DEV tasks (pass rate < 1)"]
        for t, v in inc["per_task"].items():
            if v < 1:
                lines.append(f"- {t}: {v:.2f}")
        logs = []
        for p in sorted((RUNS / st["incumbent"]).glob("*_dev_t*.json")):
            for row in json.loads(p.read_text())["rows"]:
                if not row["ok"] and row.get("log"):
                    logs.append(f"- {row['id']} ({row.get('failure_kind')}): {row['log']}")
        lines += ["", "## Failing run logs (read these)"] + logs[:30]
    tried = sorted(p.stem for p in (HERE / "candidates").glob("*.json"))
    lines += ["", "## Candidate files already written", ", ".join(tried)]
    return "\n".join(lines)


def cmd_digest(a):
    print(digest())


def cmd_touched(a):
    hits = touched_held_out(pathlib.Path(a.path).read_text(encoding="utf-8", errors="replace"))
    print(json.dumps({"touched": bool(hits), "markers": hits}))
    sys.exit(1 if hits else 0)


# ---------------------------------------------------------------- automated loop
TRANSIENT = re.compile(r"rate.?limit|overloaded|timed? ?out|\b5\d\d\b|temporarily|usage limit|try again", re.I)
FATAL = re.compile(r"not logged in|please run /login|invalid api key|authentication|unauthori[sz]ed", re.I)


def load_loop():
    return json.loads(LOOP_STATE.read_text()) if LOOP_STATE.exists() else {"iteration": 0}


def propose(it, a):
    """One proposer session (`claude -p`). Auto-resumes after transient failures; stops on auth errors.
    ANTHROPIC_API_KEY is removed so the proposer runs on the user's Claude Code login, not an API key."""
    prompt = ((HERE / "SKILL.md").read_text(encoding="utf-8") + "\n\n" + digest() +
              f"\n\nThis is iteration {it}. Implement ONE mechanism and write {PENDING} (candidate JSON, name "
              f"unique, parent = current incumbent). Do not run meta_harness.py eval or promote yourself.")
    env = {k: v for k, v in os.environ.items() if k != "ANTHROPIC_API_KEY"}
    log = RUNS / f"proposer_{it:03d}.jsonl"
    cmd = [a.claude, "-p", prompt, "--output-format", "stream-json", "--verbose",
           "--allowedTools", a.allowed_tools]
    for attempt in range(6):
        p = subprocess.run(cmd, cwd=ROOT, env=env, capture_output=True, text=True, encoding="utf-8", errors="replace")
        log.write_text(p.stdout + "\n" + p.stderr, encoding="utf-8")
        out = p.stdout[-4000:] + p.stderr[-4000:]
        if p.returncode == 0 and PENDING.exists():
            return log
        if FATAL.search(out):
            sys.exit(f"proposer stopped: Claude Code login problem. See {log}")
        if not TRANSIENT.search(out) and p.returncode == 0:
            print(f"[loop] proposer finished without writing {PENDING.name}; skipping iteration", flush=True)
            return None
        wait = min(60 * 2 ** attempt, 3600)
        print(f"[loop] proposer failed (attempt {attempt + 1}), retrying in {wait}s", flush=True)
        time.sleep(wait)
    return None


def build_soro():
    target = ROOT / "target" / "evolve"
    subprocess.run(["cargo", "build", "--release", "--target-dir", str(target)], cwd=ROOT, check=True)
    exe = target / "release" / ("soro.exe" if os.name == "nt" else "soro")
    return str(exe)


def cmd_loop(a):
    RUNS.mkdir(parents=True, exist_ok=True)
    ls = load_loop()
    for _ in range(a.iterations):
        ls["iteration"] += 1
        it = ls["iteration"]
        LOOP_STATE.write_text(json.dumps(ls))            # one counter across relaunches
        PENDING.unlink(missing_ok=True)
        print(f"[loop] iteration {it}: proposing", flush=True)
        log = propose(it, a)
        if log is None:
            continue
        hits = touched_held_out(log.read_text(encoding="utf-8", errors="replace"))
        if hits:
            _record(it, "?", "rejected", f"proposer touched held-out material {hits}")
            continue
        cand = json.loads(PENDING.read_text(encoding="utf-8"))
        cand_path = HERE / "candidates" / f"{cand['name']}.json"
        cand_path.write_text(json.dumps(cand, indent=1), encoding="utf-8")
        try:
            soro = build_soro()
            subprocess.run(["cargo", "test", "--workspace", "--release", "--target-dir", str(ROOT / "target" / "evolve")],
                           cwd=ROOT, check=True)
        except subprocess.CalledProcessError:
            _record(it, cand["name"], "rejected", "build or tests failed")
            continue
        name = evaluate(a, cand_path, soro)
        verdict, why = promote(name, a.min_delta)
        _record(it, name, verdict, why, cand.get("hypothesis", ""))


def _record(it, name, verdict, why, hypothesis=""):
    with open(HERE / "LOG.md", "a", encoding="utf-8") as f:
        f.write(f"\n- iteration {it}, `{name}`: **{verdict}**. {why}" + (f" Hypothesis: {hypothesis}" if hypothesis else "") + "\n")
    print(f"[loop] {name}: {verdict}: {why}", flush=True)


def cmd_heldout(a):
    if not a.i_understand_this_is_final:
        sys.exit("held-out evaluation is for the final report only; pass --i-understand-this-is-final")
    st = load_state()
    if not st["incumbent"]:
        sys.exit("no incumbent")
    cand = json.loads((RUNS / st["incumbent"] / "candidate.json").read_text())
    out = RUNS / st["incumbent"] / f"{a.model.replace('/', '_')}_HELDOUT.json"
    r = run_suite(a, cand.get("mechanisms", {}), "test", out)
    st.setdefault("heldout", []).append({"incumbent": st["incumbent"], "model": a.model, "summary": r["summary"]})
    save_state(st)
    print(json.dumps(r["summary"], indent=1))


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("eval", "heldout", "loop"):
        p = sub.add_parser(name)
        if name == "eval":
            p.add_argument("candidate")
        if name in ("eval", "loop"):
            p.add_argument("--trials", type=int, default=3)
        if name == "heldout":
            p.add_argument("--i-understand-this-is-final", action="store_true")
        if name == "loop":
            p.add_argument("--iterations", type=int, default=5)
            p.add_argument("--min-delta", type=float, default=MIN_DELTA)
            p.add_argument("--claude", default="claude")
            p.add_argument("--allowed-tools", default="Read,Edit,Write,Glob,Grep,Bash(cargo:*),Bash(python:*)")
        p.add_argument("--soro", required=(name != "loop"))
        p.add_argument("--model", required=True)
        p.add_argument("--base-url", required=True)
        p.add_argument("--key-env", required=True)
        p.add_argument("--bench", choices=sorted(BENCHES), default="real")
        p.add_argument("--bench-arg", action="append", default=[],
                       help="extra argument for the bench script, e.g. --bench-arg=--root=/path/harvey-labs")
    p = sub.add_parser("promote")
    p.add_argument("name")
    p.add_argument("--min-delta", type=float, default=MIN_DELTA)
    sub.add_parser("status")
    sub.add_parser("digest")
    p = sub.add_parser("touched")
    p.add_argument("path")
    a = ap.parse_args()
    {"eval": cmd_eval, "promote": cmd_promote, "status": cmd_status, "heldout": cmd_heldout, "digest": cmd_digest,
     "touched": cmd_touched, "loop": cmd_loop}[a.cmd](a)


if __name__ == "__main__":
    main()
