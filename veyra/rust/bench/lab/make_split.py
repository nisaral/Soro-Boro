"""Build a frozen dev / held-out split over LAB tasks, in the spirit of the article.

dev  : one task per practice area (the one with the most rubric criteria, a proxy for "hardest"), so the
       loop sees every kind of work while staying cheap (~24 tasks x 3 trials).
test : N further tasks, round-robin over areas, again preferring larger rubrics; never shown to the proposer.

  python bench/lab/make_split.py --root <harvey-labs> [--test 100]
Writes bench/lab/splits/dev.txt and test.txt. Re-running with the same tasks gives the same split.
"""
import argparse, json, pathlib, sys

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from run_lab import load_task  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", required=True)
    ap.add_argument("--test", type=int, default=100)
    a = ap.parse_args()
    root = pathlib.Path(a.root).resolve() / "tasks"
    by_area = {}
    for tj in sorted(root.rglob("task.json")):
        tid = tj.parent.relative_to(root).as_posix()
        by_area.setdefault(tid.split("/")[0], []).append((len(load_task(tj.parent)["criteria"]), tid))
    for v in by_area.values():
        v.sort(key=lambda x: (-x[0], x[1]))
    dev = [v[0][1] for v in by_area.values()]
    rest = {k: v[1:] for k, v in by_area.items()}
    test, longest = [], max((len(v) for v in rest.values()), default=0)
    for i in range(longest):
        for k in sorted(rest):
            if i < len(rest[k]) and len(test) < a.test:
                test.append(rest[k][i][1])
    (HERE / "splits").mkdir(exist_ok=True)
    (HERE / "splits" / "dev.txt").write_text("# frozen dev split (one per practice area)\n" + "\n".join(dev) + "\n")
    (HERE / "splits" / "test.txt").write_text("# frozen HELD-OUT split: never read by the proposer\n" + "\n".join(test) + "\n")
    print(f"{len(by_area)} areas, dev {len(dev)}, test {len(test)}")


if __name__ == "__main__":
    main()
