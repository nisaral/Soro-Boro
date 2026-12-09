# Terminal-Bench with soro

Everything here runs through Harbor (`integrations/harbor/`). Install Harbor in its own venv and download the dataset:

```
uv venv ~/.venvs/harbor --python 3.12 && uv pip install --python ~/.venvs/harbor/Scripts/python.exe harbor
harbor download terminal-bench/terminal-bench-2-1 -o ~/harbor-data/tb21     # 89 tasks
```

## Files

| file | what |
|---|---|
| `slice15.txt` | Fixed head-to-head slice of Terminal-Bench 2.1: 4 easy, 7 medium and 4 hard tasks. Agent timeout ≤ 1800 s, memory ≤ 4 GB, no GPU, sampled with seed 20261209. |
| `splits/dev.txt` | 8 tasks (6 medium, 2 hard) for harness evolution, disjoint from the slice. |
| `splits/test.txt` | The held-out split, the same tasks as `slice15.txt`. The proposer never reads it, and `meta_harness.py touched` flags any transcript that mentions these tasks. |
| `head_to_head.py` | Runs soro and Harbor's `terminus-2` on the same tasks, model, endpoint and number of trials, then prints a paired report: mean reward, tasks solved, per-task wins and losses, tokens and time. |
| `run_tb.py` | The Terminal-Bench bench for `bench/evolve/meta_harness.py --bench tb`. Candidate keys prefixed `terminal.` go to `[run.terminal]`; other keys go to `[run.mechanisms]`. |

## Head-to-head (needs a key)

```
python bench/tb/head_to_head.py --tasks-file bench/tb/slice15.txt -k 5 -n 2 \
    --model openai/gpt-oss-120b --endpoint https://<openai-compatible>/v1 --key-env <ENV VAR NAME> --soro <abs soro>
```

- Both agents hit the same endpoint with the same model string. Harbor's own dry run shows `terminus-2` resolving to `openai/gpt-oss-120b` at the given `--base-url`.
- The official protocol is 5 trials per task (`-k 5`).
- Use `--dry-run` to print the exact `harbor` commands, and `--report agent=<job dir> ...` to rebuild the report from existing jobs.
- The 15-task slice costs about 75 trials per agent at `-k 5`. Check the provider's tokens-per-minute and per-day limits first: free tiers can't run this.

## Evolve the harness on Terminal-Bench (needs a key)

```
python bench/evolve/meta_harness.py eval bench/evolve/candidates/tb_base.json --bench tb \
    --soro <abs soro> --model openai/gpt-oss-120b --base-url https://<endpoint>/v1 --key-env <ENV VAR NAME> --trials 3
python bench/evolve/meta_harness.py promote tb_base
```

Starter candidates are `tb_keep5`, `tb_no_verifier` and `tb_freeze85`. Each is a single setting change from `tb_base`.

## Results so far

Terminal-Bench 2.0, Groq `gpt-oss-120b` free tier, 1 trial each:
- `fix-git`: 1.0;
- `prove-plus-comm`: 1.0, a clean finish in 30 s.

See `integrations/harbor/README.md`. No head-to-head has been run yet.
