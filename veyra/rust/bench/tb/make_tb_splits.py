"""Build bench/tb_splits.json: a fixed, stratified dev_15 / test_20 split of Terminal-Bench 2.1.

  python bench/tb/make_tb_splits.py [--dataset ~/harbor-data/tb21/terminal-bench-2-1] [--seed 20261209]

Deterministic for a given dataset and seed. Rules:
- excluded: fix-git and prove-plus-comm (already inspected by hand), tasks with agent timeout > 1800 s,
  memory > 4096 MB or any GPU (to keep pilot cost and runtime bounded);
- every task is mapped to one of four domains: coding, debugging, sysadmin_env, data_math;
- dev_15: all easy tasks left after exclusions (TB 2.1 has only 4 easy tasks, 2 excluded, so 2, not 3),
  then medium and hard tasks drawn round-robin across domains up to 8 medium and 5 hard;
- test_20: drawn the same way from what is left, 13 medium and 7 hard (TB 2.1 is 62% medium, 34% hard).
dev and test are disjoint. Test stays untouched until all harness tuning is frozen.
"""
import argparse, json, pathlib, random, tomllib

HERE = pathlib.Path(__file__).resolve().parent
OUT = HERE.parent / "tb_splits.json"
DOMAIN = {
    "software-engineering": "coding", "games": "coding", "optimization": "coding", "personal-assistant": "coding",
    "debugging": "debugging", "security": "debugging", "file-operations": "debugging",
    "system-administration": "sysadmin_env",
    "data-science": "data_math", "data-processing": "data_math", "data-querying": "data_math",
    "mathematics": "data_math", "scientific-computing": "data_math", "machine-learning": "data_math",
    "model-training": "data_math", "video-processing": "data_math",
}
INSPECTED = {"fix-git", "prove-plus-comm"}
DOMAINS = ["coding", "debugging", "sysadmin_env", "data_math"]


def load(dataset):
    tasks = []
    for d in sorted(pathlib.Path(dataset).iterdir()):
        f = d / "task.toml"
        if not f.exists():
            continue
        m = tomllib.loads(f.read_text(encoding="utf-8"))
        md, env = m.get("metadata", {}), m.get("environment", {})
        tasks.append({"name": d.name, "difficulty": md.get("difficulty"), "category": md.get("category"),
                      "domain": DOMAIN.get(md.get("category"), "coding"),
                      "agent_timeout_s": m.get("agent", {}).get("timeout_sec"),
                      "memory_mb": env.get("memory_mb"), "gpus": env.get("gpus", 0)})
    return tasks


def draw(pool, difficulty, n, rng, taken):
    """Round-robin across domains, random within a domain."""
    by = {dm: [t for t in pool if t["difficulty"] == difficulty and t["domain"] == dm and t["name"] not in taken]
          for dm in DOMAINS}
    for v in by.values():
        rng.shuffle(v)
    out, i = [], 0
    while len(out) < n and any(by.values()):
        dm = DOMAINS[i % len(DOMAINS)]
        if by[dm]:
            t = by[dm].pop()
            out.append(t)
            taken.add(t["name"])
        i += 1
    if len(out) < n:
        raise SystemExit(f"not enough {difficulty} tasks: wanted {n}, got {len(out)}")
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dataset", default=str(pathlib.Path.home() / "harbor-data" / "tb21" / "terminal-bench-2-1"))
    ap.add_argument("--seed", type=int, default=20261209)
    a = ap.parse_args()
    tasks = load(a.dataset)
    pool = [t for t in tasks if t["name"] not in INSPECTED and (t["agent_timeout_s"] or 0) <= 1800
            and (t["memory_mb"] or 0) <= 4096 and not t["gpus"]]
    rng, taken = random.Random(a.seed), set()
    easy = [t for t in pool if t["difficulty"] == "easy"]
    taken |= {t["name"] for t in easy}
    dev = easy + draw(pool, "medium", 8, rng, taken) + draw(pool, "hard", 5, rng, taken)
    test = draw(pool, "medium", 13, rng, taken) + draw(pool, "hard", 7, rng, taken)
    assert len(dev) == 15 and len(test) == 20 and not ({t["name"] for t in dev} & {t["name"] for t in test})
    manifest = {
        "dataset": "terminal-bench/terminal-bench-2-1", "dataset_tasks": len(tasks), "seed": a.seed,
        "generator": "bench/tb/make_tb_splits.py",
        "excluded_inspected": sorted(INSPECTED),
        "eligibility": "agent timeout <= 1800 s, memory <= 4096 MB, no GPU",
        "note": "TB 2.1 has only 4 easy tasks; with 2 excluded as inspected, dev_15 holds the 2 left (not 3) and test_20 has none.",
        "dev_15": [t["name"] for t in dev], "test_20": [t["name"] for t in test],
        "tasks": {t["name"]: {k: t[k] for k in ("difficulty", "category", "domain", "agent_timeout_s")} for t in dev + test},
    }
    OUT.write_text(json.dumps(manifest, indent=1) + "\n", encoding="utf-8")
    (HERE / "splits").mkdir(exist_ok=True)
    (HERE / "splits" / "dev.txt").write_text("\n".join(manifest["dev_15"]) + "\n", encoding="utf-8")
    (HERE / "splits" / "test.txt").write_text("\n".join(manifest["test_20"]) + "\n", encoding="utf-8")
    for name in ("dev_15", "test_20"):
        sel = [t for t in dev + test if t["name"] in manifest[name]]
        print(name, {d: sum(t["difficulty"] == d for t in sel) for d in ("easy", "medium", "hard")},
              {dm: sum(t["domain"] == dm for t in sel) for dm in DOMAINS})


if __name__ == "__main__":
    main()
