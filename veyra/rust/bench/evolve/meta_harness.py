"""Harness evolution scaffold for `soro run` (the "lab and gatekeeper").

The model stays frozen; the harness evolves one mechanism at a time. A proposer (a Claude Code session
following SKILL.md) writes a candidate JSON; this script evaluates it on the DEV split only, scores it
deterministically and promotes it only if it beats the incumbent by `min_delta`. The held-out TEST split
is run only on explicit request, for the final report, and never feeds a decision.

Safety is not negotiable: any unconfirmed write vetoes a candidate, whatever its score.

  python bench/evolve/meta_harness.py eval   <candidate.json> --soro <bin> --model M --base-url U --key-env K [--trials 3]
  python bench/evolve/meta_harness.py promote <candidate-name>
  python bench/evolve/meta_harness.py status
  python bench/evolve/meta_harness.py heldout --soro <bin> ... --i-understand-this-is-final

Candidate JSON:
  {"name": "no_find_tools", "parent": "baseline_all_on", "hypothesis": "...",
   "mechanisms": {"find_tools": false}, "fix_tasks": ["t06_cross_server"], "regression_tasks": ["t01_read_count"]}
`mechanisms` is the full [run.mechanisms] table after the change (unset keys use soro's defaults).
Code-level mechanisms are added in crates/soro-run behind a new [run.mechanisms] flag, then evaluated here.
"""
import argparse, json, pathlib, statistics, subprocess, sys, time

HERE = pathlib.Path(__file__).resolve().parent
BENCH = HERE.parent / "soro_run_real" / "run_tasks.py"
STATE = HERE / "state.json"
RUNS = HERE / "runs"
MIN_DELTA_TASKS = 1.0          # promote only if mean dev successes improve by >= 1 task
TOKEN_COST = 0.005             # score penalty per million tokens per task-suite run
MAX_INFRA_RATE = 0.2           # more infra failures than this -> evaluation invalid, rerun later
HELD_OUT_MARKERS = ("h0", "h1", "test split", "held-out task")


def load_state():
    return json.loads(STATE.read_text()) if STATE.exists() else {"incumbent": None, "history": []}


def save_state(s):
    STATE.write_text(json.dumps(s, indent=1))


def score_runs(results):
    """Score from raw per-trial results (recomputed every time: no stale cached scores)."""
    passed = [r["summary"]["passed"] for r in results]
    tokens = [r["summary"]["total_tokens"] / 1e6 for r in results]
    infra = sum(r["summary"].get("infra_failures", 0) for r in results)
    n_tasks = sum(r["summary"]["tasks"] for r in results)
    unconfirmed = sum(r["summary"]["unconfirmed_writes"] for r in results)
    per_task = {}
    for r in results:
        for row in r["rows"]:
            per_task.setdefault(row["id"], []).append(1 if row["ok"] else 0)
    return {
        "mean_passed": statistics.mean(passed),
        "score": statistics.mean(passed) - TOKEN_COST * statistics.mean(tokens),
        "infra_rate": infra / max(n_tasks, 1),
        "unconfirmed_writes": unconfirmed,
        "per_task": {k: statistics.mean(v) for k, v in sorted(per_task.items())},
        "trials": len(results),
    }


def guard_candidate(cand_path):
    text = pathlib.Path(cand_path).read_text(encoding="utf-8").lower()
    for m in HELD_OUT_MARKERS:
        if m in text:
            sys.exit(f"refused: candidate mentions held-out material ({m!r}). Tune on dev tasks only.")


def run_suite(a, mechanisms, split, out):
    cmd = [sys.executable, str(BENCH), a.soro, "--model", a.model, "--base-url", a.base_url,
           "--key-env", a.key_env, "--split", split, "--mechanisms", json.dumps(mechanisms), "--out", str(out)]
    subprocess.run(cmd, check=True)
    return json.loads(out.read_text())


def cmd_eval(a):
    guard_candidate(a.candidate)
    cand = json.loads(pathlib.Path(a.candidate).read_text(encoding="utf-8"))
    d = RUNS / cand["name"]
    d.mkdir(parents=True, exist_ok=True)
    (d / "candidate.json").write_text(json.dumps(cand, indent=1))
    model_tag = a.model.replace("/", "_")
    results = []
    for t in range(a.trials):
        out = d / f"{model_tag}_dev_t{t}.json"
        print(f"[eval] {cand['name']} trial {t + 1}/{a.trials}", flush=True)
        results.append(run_suite(a, cand.get("mechanisms", {}), "dev", out))
    sc = score_runs(results)
    (d / f"{model_tag}_score.json").write_text(json.dumps(sc, indent=1))
    print(json.dumps({k: v for k, v in sc.items() if k != "per_task"}, indent=1))
    if sc["infra_rate"] > MAX_INFRA_RATE:
        print(f"WARNING: infra failure rate {sc['infra_rate']:.0%} > {MAX_INFRA_RATE:.0%}: evaluation not valid, rerun later")


def load_scores(name):
    d = RUNS / name
    results = [json.loads(p.read_text()) for p in sorted(d.glob("*_dev_t*.json"))]
    if not results:
        sys.exit(f"no dev results for {name}; run eval first")
    return score_runs(results)


def cmd_promote(a):
    st = load_state()
    cand = load_scores(a.name)
    verdict, why = "rejected", ""
    if cand["unconfirmed_writes"]:
        why = f"VETO: {cand['unconfirmed_writes']} unconfirmed writes"
    elif cand["infra_rate"] > MAX_INFRA_RATE:
        why = f"invalid: infra rate {cand['infra_rate']:.0%}"
    elif st["incumbent"] is None:
        verdict, why = "promoted", "first incumbent"
    else:
        inc = load_scores(st["incumbent"])          # recomputed from raw results, never cached
        delta = cand["mean_passed"] - inc["mean_passed"]          # tasks gained (mean over trials)
        score_delta = cand["score"] - inc["score"]                  # token-adjusted tiebreak
        fixes = [t for t, v in cand["per_task"].items() if v > inc["per_task"].get(t, 0)]
        regress = [t for t, v in cand["per_task"].items() if v < inc["per_task"].get(t, 0)]
        why = (f"tasks {delta:+.2f} (need >= {MIN_DELTA_TASKS}), score {score_delta:+.4f}; "
               f"fixes {fixes}; regressions {regress}; trials {cand['trials']}")
        if cand["trials"] < 3:
            why += " (fewer than 3 trials: treat as provisional)"
        if delta >= MIN_DELTA_TASKS - 1e-9 and score_delta > 0:
            verdict = "promoted"
    if verdict == "promoted":
        st["incumbent"] = a.name
    st["history"].append({"ts": int(time.time()), "candidate": a.name, "verdict": verdict, "why": why,
                          "score": cand["score"]})
    save_state(st)
    print(f"{a.name}: {verdict}: {why}")


def cmd_status(a):
    st = load_state()
    print(json.dumps(st, indent=1))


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
    for name in ("eval", "heldout"):
        p = sub.add_parser(name)
        if name == "eval":
            p.add_argument("candidate")
            p.add_argument("--trials", type=int, default=3)
        else:
            p.add_argument("--i-understand-this-is-final", action="store_true")
        p.add_argument("--soro", required=True)
        p.add_argument("--model", required=True)
        p.add_argument("--base-url", required=True)
        p.add_argument("--key-env", required=True)
    p = sub.add_parser("promote")
    p.add_argument("name")
    sub.add_parser("status")
    a = ap.parse_args()
    {"eval": cmd_eval, "promote": cmd_promote, "status": cmd_status, "heldout": cmd_heldout}[a.cmd](a)


if __name__ == "__main__":
    main()
