"""Head-to-head on Terminal-Bench via Harbor: soro vs Harbor's terminus-2 on the SAME tasks, model,
endpoint and number of trials, then a paired report (pass rate, per-task wins/losses, tokens, time).

  # print the exact harbor commands, run nothing
  python bench/tb/head_to_head.py --dry-run --tasks fix-git prove-plus-comm --model openai/gpt-oss-120b \
      --endpoint https://api.example.com/v1 --key-env MY_KEY --soro /abs/soro

  # run (needs a key with enough quota; 5 trials per task is the official protocol)
  python bench/tb/head_to_head.py --tasks-file bench/tb/slice15.txt -k 5 -n 2 --model ... --endpoint ... --key-env ...

  # report only, from existing job directories
  python bench/tb/head_to_head.py --report soro=<job dir> terminus-2=<job dir>

The model string is passed as-is to soro (OpenAI-compatible endpoint) and as `openai/<model>` to
terminus-2 (LiteLLM's OpenAI-compatible route) with the same --base-url and key env var, so both
agents hit the same weights through the same endpoint.
"""
import argparse, json, os, pathlib, statistics, subprocess, sys, time
from datetime import datetime

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
DEFAULT_DATASET = pathlib.Path.home() / "harbor-data" / "tb21" / "terminal-bench-2-1"
HARBOR = pathlib.Path.home() / ".venvs" / "harbor" / ("Scripts/harbor.exe" if os.name == "nt" else "bin/harbor")


def harbor_cmd(a, agent, job_name):
    cmd = [str(a.harbor), "run", "-p", str(a.dataset), "-n", str(a.n), "-k", str(a.k), "-y", "-q",
           "-o", str(a.jobs_dir), "--job-name", job_name]
    for t in a.tasks:
        cmd += ["-i", t]
    if agent == "soro":
        cmd += ["-a", "integrations.harbor.soro_harbor_agent:SoroAgent", "-m", a.model,
                "--ak", f"soro_bin={a.soro}", "--ak", f"endpoint={a.endpoint}", "--ak", f"api_key_env={a.key_env}",
                "--ak", f"max_wall_s={a.max_wall_s}"]
    elif agent == "terminus-2":
        cmd += ["-a", "terminus-2", "-m", a.terminus_model or f"openai/{a.model}", "--base-url", a.endpoint,
                "--api-key-name", a.key_env]
    else:
        cmd += ["-a", agent, "-m", a.model]
    return cmd


def parse_ts(s):
    try:
        return datetime.fromisoformat(str(s).replace("Z", "+00:00")).timestamp()
    except Exception:
        return None


def load_job(job_dir):
    """Per trial: task, reward, tokens, wall seconds, exception."""
    rows = []
    for rf in sorted(pathlib.Path(job_dir).glob("*/result.json")):
        t = json.loads(rf.read_text(encoding="utf-8"))
        ar = t.get("agent_result") or {}
        vr = (t.get("verifier_result") or {}).get("rewards") or {}
        s, f = parse_ts(t.get("started_at")), parse_ts(t.get("finished_at"))
        rows.append({
            "task": t.get("task_name"), "reward": float(vr.get("reward", 0.0) or 0.0),
            "in_tokens": ar.get("n_input_tokens") or 0, "out_tokens": ar.get("n_output_tokens") or 0,
            "wall_s": round(f - s, 1) if s and f else None, "exception": bool(t.get("exception_info")),
        })
    return rows


def summarize(rows):
    by_task = {}
    for r in rows:
        by_task.setdefault(r["task"], []).append(r)
    walls = [r["wall_s"] for r in rows if r["wall_s"] is not None]
    return {
        "trials": len(rows),
        "mean_reward": statistics.mean([r["reward"] for r in rows]) if rows else 0.0,
        "tasks_solved_any": sum(1 for v in by_task.values() if any(x["reward"] >= 1 for x in v)),
        "tasks": len(by_task),
        "mean_tokens": statistics.mean([r["in_tokens"] + r["out_tokens"] for r in rows]) if rows else 0,
        "mean_wall_s": statistics.mean(walls) if walls else None,
        "exceptions": sum(r["exception"] for r in rows),
        "per_task": {k: statistics.mean([x["reward"] for x in v]) for k, v in sorted(by_task.items())},
    }


def report(jobs):
    sums = {agent: summarize(load_job(d)) for agent, d in jobs.items()}
    agents = list(sums)
    lines = ["| agent | trials | mean reward | tasks solved (any trial) | mean tokens/trial | mean wall s | exceptions |",
             "|---|---|---|---|---|---|---|"]
    for a in agents:
        s = sums[a]
        lines.append(f"| {a} | {s['trials']} | {s['mean_reward']:.3f} | {s['tasks_solved_any']}/{s['tasks']} | "
                     f"{s['mean_tokens']:.0f} | {s['mean_wall_s'] if s['mean_wall_s'] is None else round(s['mean_wall_s'])} | {s['exceptions']} |")
    if len(agents) == 2:
        a, b = agents
        common = sorted(set(sums[a]["per_task"]) & set(sums[b]["per_task"]))
        wins = [t for t in common if sums[a]["per_task"][t] > sums[b]["per_task"][t]]
        losses = [t for t in common if sums[a]["per_task"][t] < sums[b]["per_task"][t]]
        delta = statistics.mean([sums[a]["per_task"][t] - sums[b]["per_task"][t] for t in common]) if common else 0.0
        tok = (sums[a]["mean_tokens"] / sums[b]["mean_tokens"] - 1) * 100 if sums[b]["mean_tokens"] else float("nan")
        lines += ["", f"Paired over {len(common)} tasks: {a} - {b} = {delta * 100:+.1f} points of mean reward; "
                      f"{a} better on {len(wins)} ({', '.join(wins) or '-'}), worse on {len(losses)} ({', '.join(losses) or '-'}); "
                      f"tokens per trial {tok:+.0f}%."]
        lines += ["", "| task | " + " | ".join(agents) + " |", "|---|" + "---|" * len(agents)]
        for t in common:
            lines.append(f"| {t} | " + " | ".join(f"{sums[x]['per_task'][t]:.2f}" for x in agents) + " |")
    return "\n".join(lines), sums


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tasks", nargs="*", default=[])
    ap.add_argument("--tasks-file")
    ap.add_argument("--agents", nargs="*", default=["soro", "terminus-2"])
    ap.add_argument("--model")
    ap.add_argument("--terminus-model", help="override the LiteLLM model string for terminus-2")
    ap.add_argument("--endpoint")
    ap.add_argument("--key-env")
    ap.add_argument("--soro", default=str(ROOT / "target" / "release" / ("soro.exe" if os.name == "nt" else "soro")))
    ap.add_argument("-k", type=int, default=5)
    ap.add_argument("-n", type=int, default=1)
    ap.add_argument("--max-wall-s", type=int, default=1800)
    ap.add_argument("--dataset", type=pathlib.Path, default=DEFAULT_DATASET)
    ap.add_argument("--jobs-dir", type=pathlib.Path, default=pathlib.Path.home() / "harbor-data" / "jobs")
    ap.add_argument("--harbor", type=pathlib.Path, default=HARBOR)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--report", nargs="*", help="agent=job_dir pairs: report only")
    ap.add_argument("--out")
    a = ap.parse_args()

    if a.report:
        jobs = dict(x.split("=", 1) for x in a.report)
    else:
        if a.tasks_file:
            a.tasks += [l.strip() for l in open(a.tasks_file) if l.strip() and not l.startswith("#")]
        if not (a.tasks and a.model and a.endpoint and a.key_env):
            sys.exit("need --tasks/--tasks-file, --model, --endpoint and --key-env (the NAME of the env var holding the key)")
        stamp = time.strftime("%Y%m%d-%H%M%S")
        jobs = {}
        for agent in a.agents:
            name = f"h2h-{agent}-{stamp}"
            cmd = harbor_cmd(a, agent, name)
            print(" ".join(f'"{c}"' if " " in c else c for c in cmd), flush=True)
            jobs[agent] = str(a.jobs_dir / name)
            if a.dry_run:
                continue
            env = {**os.environ, "PYTHONPATH": str(ROOT), "PYTHONWARNINGS": "ignore"}
            subprocess.run(cmd, cwd=ROOT, env=env, check=False)
        if a.dry_run:
            return
    md, sums = report(jobs)
    print(md)
    if a.out:
        pathlib.Path(a.out).write_text(json.dumps({"jobs": jobs, "summary": sums, "markdown": md}, indent=1), encoding="utf-8")


if __name__ == "__main__":
    main()
