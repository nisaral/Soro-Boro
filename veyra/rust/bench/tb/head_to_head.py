"""Head-to-head on Terminal-Bench via Harbor: soro vs any Harbor agents (terminus-2, hermes, mini-swe-agent,
openhands, opencode, goose, ...) on the SAME tasks, model, endpoint and number of trials, then one report:
pass rate, tasks solved, tokens per solve, time, and per-agent paired deltas vs the first agent with a
bootstrap 95% interval over tasks.

  # soro vs three other harnesses
  python bench/tb/head_to_head.py --agents soro terminus-2 hermes mini-swe-agent --tasks-file bench/tb/splits/dev.txt \
      -k 5 --model gpt-oss-120b --endpoint https://api.example.com/v1 --key-env MY_KEY --soro /abs/soro

  # let Harbor validate every agent's config without running (no real key needed)
  python bench/tb/head_to_head.py --harbor-dry-run --agents soro hermes ... (same flags)

  # print the exact harbor commands, run nothing
  python bench/tb/head_to_head.py --dry-run --tasks fix-git prove-plus-comm --model openai/gpt-oss-120b \
      --endpoint https://api.example.com/v1 --key-env MY_KEY --soro /abs/soro

  # run (needs a key with enough quota; 5 trials per task is the official protocol)
  python bench/tb/head_to_head.py --tasks-file bench/tb/splits/dev.txt -k 5 -n 2 --model ... --endpoint ... --key-env ...

  # report only, from existing job directories
  python bench/tb/head_to_head.py --report soro=<job dir> terminus-2=<job dir>

The model string is passed as-is to soro (OpenAI-compatible endpoint) and as `openai/<model>` to every
Harbor agent, with Harbor's shared --base-url / --api-key-name flags; Harbor maps those onto each agent's
own variables (OPENAI_BASE_URL for hermes and mini-swe-agent, LLM_BASE_URL for openhands, ...), so every
agent hits the same weights through the same endpoint. Override per agent with --agent-model agent=model
and pass agent kwargs with --agent-kwarg agent:key=value.
"""
import argparse, json, os, pathlib, statistics, subprocess, sys, time
from datetime import datetime

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
DEFAULT_DATASET = pathlib.Path.home() / "harbor-data" / "tb21" / "terminal-bench-2-1"
HARBOR = pathlib.Path.home() / ".venvs" / "harbor" / ("Scripts/harbor.exe" if os.name == "nt" else "bin/harbor")


def pairs(items, sep):
    out = {}
    for x in items or []:
        k, _, v = x.partition(sep)
        if not v:
            sys.exit(f"bad value {x!r}: expected key{sep}value")
        out.setdefault(k, []).append(v)
    return out


def harbor_cmd(a, agent, job_name):
    cmd = [str(a.harbor), "run", "-p", str(a.dataset), "-n", str(a.n), "-k", str(a.k), "-y", "-q",
           "-o", str(a.jobs_dir), "--job-name", job_name]
    for t in a.tasks:
        cmd += ["-i", t]
    if agent == "soro":
        cmd += ["-a", "integrations.harbor.soro_harbor_agent:SoroAgent", "-m", a.model,
                "--ak", f"soro_bin={a.soro}", "--ak", f"endpoint={a.endpoint}", "--ak", f"api_key_env={a.key_env}",
                "--ak", f"max_wall_s={a.max_wall_s}"]
    else:
        model = (a.agent_model.get(agent) or [None])[-1]
        if agent == "terminus-2" and a.terminus_model:
            model = a.terminus_model
        cmd += ["-a", agent, "-m", model or f"openai/{a.model}", "--base-url", a.endpoint, "--api-key-name", a.key_env]
    for kv in a.agent_kwarg.get(agent, []):
        cmd += ["--ak", kv]
    if a.harbor_dry_run:
        cmd += ["--dry-run"]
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
        "tokens_per_solve": (sum(r["in_tokens"] + r["out_tokens"] for r in rows) / solved) if (solved := sum(r["reward"] >= 1 for r in rows)) else None,
        "exceptions": sum(r["exception"] for r in rows),
        "per_task": {k: statistics.mean([x["reward"] for x in v]) for k, v in sorted(by_task.items())},
    }


def bootstrap_ci(diffs, n=2000, seed=0):
    """95% percentile interval of the mean paired difference, resampling tasks."""
    if len(diffs) < 2:
        return None
    import random
    rng = random.Random(seed)
    means = sorted(statistics.mean(rng.choices(diffs, k=len(diffs))) for _ in range(n))
    return means[int(0.025 * n)], means[int(0.975 * n) - 1]


def fmt(x, nd=0):
    return "-" if x is None else (f"{x:.{nd}f}" if nd else f"{round(x)}")


def report(jobs):
    sums = {agent: summarize(load_job(d)) for agent, d in jobs.items()}
    agents = list(sums)
    lines = ["| agent | trials | mean reward | tasks solved (any trial) | tokens/trial | tokens/solve | wall s/trial | exceptions |",
             "|---|---|---|---|---|---|---|---|"]
    for a in agents:
        s = sums[a]
        lines.append(f"| {a} | {s['trials']} | {s['mean_reward']:.3f} | {s['tasks_solved_any']}/{s['tasks']} | "
                     f"{s['mean_tokens']:.0f} | {fmt(s['tokens_per_solve'])} | {fmt(s['mean_wall_s'])} | {s['exceptions']} |")
    ref = agents[0] if agents else None
    if len(agents) >= 2:
        lines += ["", f"Paired vs {ref} (mean reward per task, then averaged over shared tasks; 95% bootstrap CI over tasks):", ""]
        lines += ["| agent | shared tasks | delta vs " + ref + " (points) | 95% CI | better on | worse on | tokens/trial vs " + ref + " |",
                  "|---|---|---|---|---|---|---|"]
        for b in agents[1:]:
            common = sorted(set(sums[ref]["per_task"]) & set(sums[b]["per_task"]))
            diffs = [sums[b]["per_task"][t] - sums[ref]["per_task"][t] for t in common]
            delta = statistics.mean(diffs) if diffs else 0.0
            ci = bootstrap_ci(diffs)
            wins = [t for t, d in zip(common, diffs) if d > 0]
            losses = [t for t, d in zip(common, diffs) if d < 0]
            tok = (sums[b]["mean_tokens"] / sums[ref]["mean_tokens"] - 1) * 100 if sums[ref]["mean_tokens"] else None
            lines.append(f"| {b} | {len(common)} | {delta * 100:+.1f} | "
                         f"{'-' if ci is None else f'[{ci[0] * 100:+.1f}, {ci[1] * 100:+.1f}]'} | "
                         f"{len(wins)} ({', '.join(wins) or '-'}) | {len(losses)} ({', '.join(losses) or '-'}) | "
                         f"{'-' if tok is None else f'{tok:+.0f}%'} |")
        tasks = sorted(set().union(*(sums[x]["per_task"] for x in agents)))
        lines += ["", "| task | " + " | ".join(agents) + " |", "|---|" + "---|" * len(agents)]
        for t in tasks:
            lines.append(f"| {t} | " + " | ".join(
                "-" if t not in sums[x]["per_task"] else f"{sums[x]['per_task'][t]:.2f}" for x in agents) + " |")
    return "\n".join(lines), sums


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--tasks", nargs="*", default=[])
    ap.add_argument("--tasks-file")
    ap.add_argument("--agents", nargs="*", default=["soro", "terminus-2"])
    ap.add_argument("--model")
    ap.add_argument("--terminus-model", help="override the model string for terminus-2 (same as --agent-model terminus-2=...)")
    ap.add_argument("--agent-model", nargs="*", default=[], help="agent=model overrides; default openai/<--model>")
    ap.add_argument("--agent-kwarg", nargs="*", default=[], help="agent:key=value, passed to that agent as --ak key=value")
    ap.add_argument("--harbor-dry-run", action="store_true", help="run each harbor command with --dry-run (validates config)")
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
    a.agent_model = pairs(a.agent_model, "=")
    a.agent_kwarg = pairs(a.agent_kwarg, ":")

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
        if a.dry_run or a.harbor_dry_run:
            return
    md, sums = report(jobs)
    print(md)
    if a.out:
        pathlib.Path(a.out).write_text(json.dumps({"jobs": jobs, "summary": sums, "markdown": md}, indent=1), encoding="utf-8")


if __name__ == "__main__":
    main()
