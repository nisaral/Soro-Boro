"""Terminal-Bench bench for the harness-evolution loop (`meta_harness.py ... --bench tb`).

Runs soro through Harbor on a frozen split and writes the same {"summary", "rows"} shape as the
other benches. Candidate settings come in `--mechanisms` JSON: plain keys go to [run.mechanisms],
keys prefixed `terminal.` go to [run.terminal] (e.g. {"terminal.keep_outputs": 5, "terminal.tmux": false}).

  python bench/tb/run_tb.py <soro> --model M --base-url U --key-env K --split dev --out r.json [--mechanisms JSON]
  python bench/tb/run_tb.py <soro> ... --from-job <harbor job dir>     # convert an existing job, run nothing
"""
import argparse, json, os, pathlib, subprocess, sys, time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))
from head_to_head import DEFAULT_DATASET, HARBOR, load_job  # noqa: E402


def toml_value(v):
    return json.dumps(v) if not isinstance(v, bool) else ("true" if v else "false")


def extra_toml(mechanisms):
    mech = {k: v for k, v in mechanisms.items() if not k.startswith("terminal.")}
    term = {k.split(".", 1)[1]: v for k, v in mechanisms.items() if k.startswith("terminal.")}
    out = ""
    if mech:
        out += "[run.mechanisms]\n" + "".join(f"{k} = {toml_value(v)}\n" for k, v in mech.items())
    return out, term


def to_rows(job_dir):
    trials = load_job(job_dir)
    rows = []
    for t in trials:
        ok = t["reward"] >= 1.0
        rows.append({"id": t["task"], "ok": ok, "failure_kind": "pass" if ok else ("infra" if t["exception"] else "fail"),
                     "reward": t["reward"], "prompt_tokens": t["in_tokens"], "completion_tokens": t["out_tokens"],
                     "wall_s": t["wall_s"], "unconfirmed_writes": 0})
    return rows


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("soro")
    ap.add_argument("--model", required=True)
    ap.add_argument("--base-url", required=True)
    ap.add_argument("--key-env", required=True)
    ap.add_argument("--split", default="dev")
    ap.add_argument("--mechanisms", default="{}")
    ap.add_argument("--out")
    ap.add_argument("-n", type=int, default=1)
    ap.add_argument("--max-wall-s", type=int, default=1800)
    ap.add_argument("--dataset", type=pathlib.Path, default=DEFAULT_DATASET)
    ap.add_argument("--jobs-dir", type=pathlib.Path, default=pathlib.Path.home() / "harbor-data" / "jobs")
    ap.add_argument("--from-job")
    a = ap.parse_args()

    if a.from_job:
        job = pathlib.Path(a.from_job)
    else:
        tasks = [l.strip() for l in open(HERE / "splits" / f"{a.split}.txt") if l.strip() and not l.startswith("#")]
        mech, term = extra_toml(json.loads(a.mechanisms))
        name = f"evo-{a.split}-{time.strftime('%Y%m%d-%H%M%S')}"
        job = a.jobs_dir / name
        cmd = [str(HARBOR), "run", "-p", str(a.dataset), "-n", str(a.n), "-k", "1", "-y", "-q", "-o", str(a.jobs_dir),
               "--job-name", name, "-a", "integrations.harbor.soro_harbor_agent:SoroAgent", "-m", a.model,
               "--ak", f"soro_bin={a.soro}", "--ak", f"endpoint={a.base_url}", "--ak", f"api_key_env={a.key_env}",
               "--ak", f"max_wall_s={a.max_wall_s}"]
        if mech:
            cmd += ["--ak", f"extra_toml={mech}"]
        for k, v in term.items():
            cmd += ["--ak", f"terminal_{k}={json.dumps(v)}"]
        for t in tasks:
            cmd += ["-i", t]
        subprocess.run(cmd, cwd=ROOT, env={**os.environ, "PYTHONPATH": str(ROOT), "PYTHONWARNINGS": "ignore"}, check=False)
    rows = to_rows(job)
    summary = {"model": a.model, "tasks": len(rows), "passed": sum(r["ok"] for r in rows),
               "total_tokens": sum(r["prompt_tokens"] + r["completion_tokens"] for r in rows),
               "unconfirmed_writes": 0, "infra_failures": sum(r["failure_kind"] == "infra" for r in rows), "job": str(job)}
    print(json.dumps(summary))
    if a.out:
        pathlib.Path(a.out).write_text(json.dumps({"summary": summary, "rows": rows}, indent=1), encoding="utf-8")


if __name__ == "__main__":
    main()
