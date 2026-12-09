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
| `head_to_head.py` | Runs soro and any of Harbor's built-in agents (`terminus-2`, `hermes`, `mini-swe-agent`, `openhands`, `opencode`, `goose`, ...) on the same tasks, model, endpoint and number of trials. Prints one report: mean reward, tasks solved, tokens per trial and per solve, time, and each agent's paired delta vs the first agent with a 95% bootstrap interval over tasks. |
| `run_tb.py` | The Terminal-Bench bench for `bench/evolve/meta_harness.py --bench tb`. Candidate keys prefixed `terminal.` go to `[run.terminal]`; other keys go to `[run.mechanisms]`. |

## Head-to-head (needs a key)

```
python bench/tb/head_to_head.py --agents soro terminus-2 hermes mini-swe-agent --tasks-file bench/tb/slice15.txt -k 5 -n 2     --model gpt-oss-120b --endpoint https://<openai-compatible>/v1 --key-env <ENV VAR NAME> --soro <abs soro>
```

- **Same model and endpoint for every agent.** soro gets `--model` as-is. Every Harbor agent gets `openai/<model>` plus Harbor's shared `--base-url` and `--api-key-name`, which Harbor maps onto each agent's own variables (`OPENAI_BASE_URL` for hermes and mini-swe-agent, `LLM_BASE_URL` for openhands, and so on).
- **Validate before spending.** `--harbor-dry-run` asks Harbor to check every agent's config and print where its model calls would go. A dummy key is enough. Verified 2026-12-09 for soro, terminus-2, hermes, mini-swe-agent, openhands and opencode: all five Harbor agents resolve to the given endpoint.
- **Overrides:** `--agent-model hermes=openai/<other>` changes one agent's model string. `--agent-kwarg hermes:key=value` passes `--ak key=value` to that agent only.
- **Reading the report.** The first agent is the reference. Each other agent gets a paired delta in reward points over shared tasks, with a 95% bootstrap interval over tasks. With 15 tasks, only an interval that excludes 0 is a real difference.
- **Other modes:** `--dry-run` prints the `harbor` commands without running anything. `--report agent=<job dir> ...` rebuilds the report from existing jobs, and `--out file.json` saves it.
- **Cost:** the official protocol is 5 trials per task (`-k 5`), so the 15-task slice is about 75 trials per agent. Check the provider's tokens-per-minute and per-day limits first: free tiers can't run this.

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
