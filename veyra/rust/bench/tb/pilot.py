"""The 30-trial pilot: soro vs terminus-2 on dev_15 (bench/tb_splits.json), 1 trial each, same model,
endpoint, Harbor time limits and concurrency (-n 1). Then a paired report and an automatic autopsy.

  # 1. smoke: one cheap task through terminus-2 with the exact pilot settings
  python bench/tb/pilot.py smoke --model gpt-oss-120b --endpoint https://<endpoint>/v1 --key-env <VAR>

  # 2. the pilot (prints every harbor command first; --dry-run prints only)
  python bench/tb/pilot.py run --model ... --endpoint ... --key-env <VAR> --soro <abs soro>

  # 3. report from existing jobs (run does this at the end)
  python bench/tb/pilot.py report --jobs soro=<dir>[,<dir>...] terminus-2=<dir> [--out reports/pilot.json]

Time limits: Harbor kills an agent at the task's own agent timeout but does not tell the agent what
it is. soro plans its phases (EXPLORE / EXECUTE / FREEZE at 75%) from max_wall_s, so soro's tasks
run in groups by timeout with max_wall_s = timeout - 60 s. terminus-2 gets the same Harbor limits.

Tokens: Harbor's n_input_tokens includes cached tokens, so effective tokens = input + output;
cached tokens are reported separately when the agent records them.
"""
import argparse, json, os, pathlib, statistics, subprocess, sys, time, tomllib
from types import SimpleNamespace

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))
import head_to_head as h2h  # noqa: E402

SPLITS = HERE.parent / "tb_splits.json"
SMOKE_TASK = "cobol-modernization"   # dev_15's cheapest task (easy, 900 s)
MARGIN_S = 60
FEATURE_EVENTS = ["verifier_rejected_finish", "freeze_blocked_cmd", "rollback_triggered", "rollback",
                  "digest_truncated", "aging_evicted", "read_dedupe", "stuck_warning", "verification_unresolved",
                  "bad_tool_call", "tool_call_salvaged", "rollback_failed"]


def task_timeouts(dataset, tasks):
    out = {}
    for t in tasks:
        m = tomllib.loads((pathlib.Path(dataset) / t / "task.toml").read_text(encoding="utf-8"))
        out[t] = int(m.get("agent", {}).get("timeout_sec") or 900)
    return out


def base_args(a, tasks, max_wall_s=1800):
    return SimpleNamespace(harbor=a.harbor, dataset=a.dataset, n=1, k=1, jobs_dir=a.jobs_dir, tasks=tasks, model=a.model,
                           endpoint=a.endpoint, key_env=a.key_env, soro=a.soro, max_wall_s=max_wall_s, terminus_model=None,
                           agent_model={}, agent_kwarg={}, harbor_dry_run=a.dry_run)


def launch(cmd, dry):
    print(" ".join(f'"{c}"' if " " in c else c for c in cmd), flush=True)
    if not dry or "--dry-run" in cmd:
        env = {**os.environ, "PYTHONPATH": str(ROOT), "PYTHONWARNINGS": "ignore"}
        subprocess.run(cmd, cwd=ROOT, env=env, check=False)


# ---------------------------------------------------------------- loading


def load_trials(job_dirs):
    """task -> trial dict (1 trial per task in the pilot; the last one wins if there are more)."""
    out = {}
    for d in job_dirs:
        for rf in sorted(pathlib.Path(d).glob("*/result.json")):
            t = json.loads(rf.read_text(encoding="utf-8"))
            ar = t.get("agent_result") or {}
            vr = (t.get("verifier_result") or {}).get("rewards") or {}
            s, f = h2h.parse_ts(t.get("started_at")), h2h.parse_ts(t.get("finished_at"))
            log = rf.parent / "agent" / "soro_run.jsonl"
            out[t.get("task_name")] = {
                "reward": float(vr.get("reward", 0.0) or 0.0),
                "in_tokens": ar.get("n_input_tokens") or 0, "cache_tokens": ar.get("n_cache_tokens") or 0,
                "out_tokens": ar.get("n_output_tokens") or 0,
                "wall_s": round(f - s, 1) if s and f else None,
                "exception": (t.get("exception_info") or {}).get("exception_type") if t.get("exception_info") else None,
                "trial_dir": str(rf.parent), "soro_log": str(log) if log.exists() else None,
            }
    return out


def soro_events(path):
    evs = []
    for line in open(path, encoding="utf-8"):
        try:
            evs.append(json.loads(line))
        except json.JSONDecodeError:
            pass
    return evs


# ---------------------------------------------------------------- autopsy


def autopsy(trial):
    """First-pass root cause from the soro log. Returns (label, evidence). The labels are the
    pilot's six classes; 'suspected' ones must be confirmed by reading the trial before acting."""
    if not trial.get("soro_log"):
        return "shell/bridge/tool bug", {"why": f"no soro log (exception: {trial.get('exception')})"}
    evs = soro_events(trial["soro_log"])
    count = {k: sum(1 for e in evs if e["event"] == k) for k in FEATURE_EVENTS}
    end = next((e for e in reversed(evs) if e["event"] == "end"), None)
    outcome = (end or {}).get("outcome", {}) or {}
    status = outcome.get("status", "killed (no end event)")
    shells = [e for e in evs if e["event"] == "shell"]
    timeouts = sum(1 for e in shells if e.get("exit") is None)
    reads = [e for e in evs if e["event"] == "msg" and e["message"].get("role") == "assistant"
             and "read_obs" in json.dumps(e["message"].get("tool_calls") or [])]
    ev = {"status": status, "steps": (end or {}).get("steps"), "events": {k: v for k, v in count.items() if v},
          "cmd_timeouts": timeouts, "read_obs_calls": len(reads), "phase_at_end": (end or {}).get("phase")}
    if status == "error" or count["rollback_failed"] or count["bad_tool_call"] >= 3 or trial.get("exception") not in (None, "AgentTimeoutError"):
        return "shell/bridge/tool bug", ev
    # A finish the gate rejected and the run then never finished: the verifier may have been wrong.
    if count["verifier_rejected_finish"] and (status != "done" or count["verification_unresolved"]):
        return "verifier false-reject (suspected)", ev
    if count["freeze_blocked_cmd"]:
        return "freeze stopped real work (suspected)", ev
    if status == "stuck" or count["rollback_triggered"] >= 2 or count["read_dedupe"] >= 4:
        return "unrecovered thrashing loop", ev
    # Outputs were cut and the model went back for them, or never did and failed anyway.
    if (count["digest_truncated"] or count["aging_evicted"]) and (len(reads) >= 3 or status != "done"):
        return "aging or digest hid a needed line (suspected)", ev
    return "pure model miss", ev


# ---------------------------------------------------------------- report


def median(xs):
    xs = [x for x in xs if x is not None]
    return statistics.median(xs) if xs else None


def report(jobs, tasks=None):
    trials = {agent: load_trials(dirs) for agent, dirs in jobs.items()}
    soro, ter = trials.get("soro", {}), trials.get("terminus-2", {})
    tasks = tasks or sorted(set(soro) | set(ter))
    lines = ["| agent | trials | pass rate | median wall s | effective tokens / solved task | cached tokens | exceptions |",
             "|---|---|---|---|---|---|---|"]
    summary = {}
    for agent, tr in trials.items():
        rows = [tr[t] for t in tasks if t in tr]
        solved = sum(r["reward"] >= 1 for r in rows)
        eff = sum(r["in_tokens"] + r["out_tokens"] for r in rows)
        summary[agent] = {"trials": len(rows), "solved": solved, "pass_rate": solved / len(rows) if rows else 0.0,
                          "median_wall_s": median([r["wall_s"] for r in rows]),
                          "effective_tokens": eff, "effective_tokens_per_solve": eff / solved if solved else None,
                          "cached_tokens": sum(r["cache_tokens"] for r in rows),
                          "exceptions": sum(1 for r in rows if r["exception"])}
        s = summary[agent]
        lines.append(f"| {agent} | {s['trials']} | {s['solved']}/{s['trials']} ({s['pass_rate']:.0%}) | {h2h.fmt(s['median_wall_s'])} | "
                     f"{h2h.fmt(s['effective_tokens_per_solve'])} | {s['cached_tokens'] or '-'} | {s['exceptions']} |")
    cells = {"both_pass": [], "soro_only": [], "terminus_only": [], "both_fail": [], "missing": []}
    for t in tasks:
        if t not in soro or t not in ter:
            cells["missing"].append(t)
            continue
        a, b = soro[t]["reward"] >= 1, ter[t]["reward"] >= 1
        cells["both_pass" if a and b else "soro_only" if a else "terminus_only" if b else "both_fail"].append(t)
    lines += ["", "| | terminus-2 pass | terminus-2 fail |", "|---|---|---|",
              f"| **soro pass** | both_pass: {len(cells['both_pass'])} | soro_only: {len(cells['soro_only'])} |",
              f"| **soro fail** | terminus_only: {len(cells['terminus_only'])} | both_fail: {len(cells['both_fail'])} |", ""]
    for k, v in cells.items():
        if v:
            lines.append(f"- {k}: {', '.join(v)}")
    # Autopsy: every terminus_only, and every both_fail where a soro feature fired.
    autopsies = {}
    for t in cells["terminus_only"] + cells["both_fail"]:
        label, ev = autopsy(soro[t])
        fired = any(k in ev.get("events", {}) for k in FEATURE_EVENTS[:6]) if isinstance(ev, dict) else False
        if t in cells["terminus_only"] or fired:
            autopsies[t] = {"cell": "terminus_only" if t in cells["terminus_only"] else "both_fail", "label": label,
                            "evidence": ev, "trial_dir": soro[t]["trial_dir"]}
    if autopsies:
        lines += ["", "Autopsy (first pass from the soro logs; '(suspected)' labels need a read of the trial before any fix):", "",
                  "| task | cell | root cause | evidence |", "|---|---|---|---|"]
        for t, x in autopsies.items():
            e = x["evidence"]
            lines.append(f"| {t} | {x['cell']} | {x['label']} | status={e.get('status')}, steps={e.get('steps')}, "
                         f"events={e.get('events')}, cmd timeouts={e.get('cmd_timeouts')}, read_obs={e.get('read_obs_calls')} |")
    by_label = {}
    for x in autopsies.values():
        by_label[x["label"]] = by_label.get(x["label"], 0) + 1
    return "\n".join(lines), {"summary": summary, "matrix": cells, "autopsy": autopsies, "by_label": by_label}


# ---------------------------------------------------------------- main


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["smoke", "run", "report"])
    ap.add_argument("--model")
    ap.add_argument("--endpoint")
    ap.add_argument("--key-env")
    ap.add_argument("--soro", default=str(ROOT / "target" / "release" / ("soro.exe" if os.name == "nt" else "soro")))
    ap.add_argument("--dataset", type=pathlib.Path, default=h2h.DEFAULT_DATASET)
    ap.add_argument("--jobs-dir", type=pathlib.Path, default=pathlib.Path.home() / "harbor-data" / "jobs")
    ap.add_argument("--harbor", type=pathlib.Path, default=h2h.HARBOR)
    ap.add_argument("--split", default="dev_15")
    ap.add_argument("--dry-run", action="store_true", help="print harbor commands; with run, also let Harbor validate them")
    ap.add_argument("--jobs", nargs="*", help="report: agent=dir[,dir...]")
    ap.add_argument("--out")
    a = ap.parse_args()
    manifest = json.loads(SPLITS.read_text(encoding="utf-8"))
    if a.split == "test_20" and not os.environ.get("SORO_UNFREEZE_TEST"):
        sys.exit("test_20 is held out until harness tuning is frozen (set SORO_UNFREEZE_TEST=1 to run it on purpose)")
    tasks = manifest[a.split]

    if a.cmd == "report":
        jobs = {k: v.split(",") for k, v in (x.split("=", 1) for x in a.jobs or [])}
    else:
        if not (a.model and a.endpoint and a.key_env):
            sys.exit("need --model, --endpoint and --key-env (the NAME of the env var holding the key)")
        if not a.dry_run and not os.environ.get(a.key_env):
            sys.exit(f"env var {a.key_env} is not set")
        stamp = time.strftime("%Y%m%d-%H%M%S")
        if a.cmd == "smoke":
            name = f"pilot-smoke-terminus-2-{stamp}"
            launch(h2h.harbor_cmd(base_args(a, [SMOKE_TASK]), "terminus-2", name), a.dry_run)
            if not a.dry_run:
                tr = load_trials([a.jobs_dir / name]).get(SMOKE_TASK)
                print(json.dumps(tr, indent=1) if tr else "no result: check the job log")
                ok = tr and not tr["exception"] and tr["in_tokens"] > 0
                print("SMOKE OK: terminus-2 ran end to end and spent tokens" if ok else "SMOKE FAILED: fix before the pilot")
            return
        jobs = {"soro": [], "terminus-2": []}
        groups = {}
        for t, s in task_timeouts(a.dataset, tasks).items():
            groups.setdefault(s, []).append(t)
        for s, ts in sorted(groups.items()):
            name = f"pilot-soro-{s}s-{stamp}"
            launch(h2h.harbor_cmd(base_args(a, ts, max_wall_s=s - MARGIN_S), "soro", name), a.dry_run)
            jobs["soro"].append(str(a.jobs_dir / name))
        name = f"pilot-terminus-2-{stamp}"
        launch(h2h.harbor_cmd(base_args(a, tasks), "terminus-2", name), a.dry_run)
        jobs["terminus-2"].append(str(a.jobs_dir / name))
        if a.dry_run:
            return
    md, data = report(jobs, None if a.cmd == "report" else tasks)
    print(md)
    out = pathlib.Path(a.out or (ROOT / "bench" / "tb" / "results" / f"pilot-{time.strftime('%Y%m%d-%H%M%S')}.json"))
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({"jobs": jobs, "split": a.split, "tasks": tasks, "markdown": md, **data}, indent=1), encoding="utf-8")
    out.with_suffix(".md").write_text(md + "\n", encoding="utf-8")
    print(f"\nsaved {out} and {out.with_suffix('.md')}")


if __name__ == "__main__":
    main()
