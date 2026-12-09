# Terminal-Bench with soro

Everything here runs through Harbor (`integrations/harbor/`). Install Harbor in its own venv and download the dataset:

```
uv venv ~/.venvs/harbor --python 3.12 && uv pip install --python ~/.venvs/harbor/Scripts/python.exe harbor
harbor download terminal-bench/terminal-bench-2-1 -o ~/harbor-data/tb21     # 89 tasks
```

## Files

| file | what |
|---|---|
| `../tb_splits.json` | The fixed split manifest, from `make_tb_splits.py` with seed 20261209. `dev_15` is for the pilot and tuning: 2 easy, 8 medium and 5 hard tasks. `test_20` is held out: 13 medium and 7 hard. Both are stratified over coding, debugging, sysadmin/env and data/math. Rules: `fix-git` and `prove-plus-comm` are excluded (already inspected), and so is any task with an agent timeout over 1800 s, over 4 GB of memory, or a GPU. TB 2.1 has only 4 easy tasks, so dev has 2, not 3. |
| `make_tb_splits.py` | Rebuilds the manifest and `splits/*.txt` deterministically. |
| `splits/dev.txt`, `splits/test.txt` | The two splits as plain task lists. `meta_harness.py touched` flags any transcript that mentions a test task. |
| `pilot.py` | The 30-trial pilot: soro vs terminus-2 on `dev_15`, 1 trial each. Has a `smoke` step, then a paired report and an automatic first-pass autopsy. It refuses `test_20`. |
| `head_to_head.py` | Runs soro and any of Harbor's built-in agents (`terminus-2`, `hermes`, `mini-swe-agent`, `openhands`, `opencode`, `goose`, ...) on the same tasks, model, endpoint and number of trials. Prints one report: mean reward, tasks solved, tokens per trial and per solve, time, and each agent's paired delta vs the first agent with a 95% bootstrap interval over tasks. |
| `run_tb.py` | The Terminal-Bench bench for `bench/evolve/meta_harness.py --bench tb`. Candidate keys prefixed `terminal.` go to `[run.terminal]`; other keys go to `[run.mechanisms]`. |

## Pilot (needs a key)

```
python bench/tb/pilot.py smoke --model gpt-oss-120b --endpoint https://<endpoint>/v1 --key-env <ENV VAR NAME>
python bench/tb/pilot.py run   --model gpt-oss-120b --endpoint https://<endpoint>/v1 --key-env <ENV VAR NAME> --soro <abs soro>
```

1. **`smoke`** runs one cheap task (`cobol-modernization`) through terminus-2 with the pilot's exact model, endpoint, Harbor limits and `-n 1`. It must print `SMOKE OK` before the pilot starts.
2. **`run`** runs soro, with all defaults on, and terminus-2 on all 15 tasks, then writes `results/pilot-<time>.json` and `.md`. The report has:
   - pass rate, median wall time, and effective tokens per solved task (Harbor's input count already includes cached tokens; cached tokens are also shown on their own);
   - the 2×2 paired matrix: `both_pass`, `soro_only`, `terminus_only`, `both_fail`;
   - an autopsy of every `terminus_only` task, and of every `both_fail` task where a soro feature fired. Each gets one of six labels, with evidence from soro's events: verifier false-reject, freeze stopped real work, aging or digest hid a needed line, shell/bridge/tool bug, unrecovered thrashing loop, or pure model miss. Labels marked "(suspected)" are only a first pass: read the trial before changing anything.
3. **Time limits.** Harbor kills an agent at the task's timeout without telling it what that is. soro plans its phases from `max_wall_s`, so its tasks run in groups by timeout, with `max_wall_s` set to the timeout minus 60 s.

## Ablations

Each heuristic can be switched off on its own: `soro run --terminal --no-aging --no-verifier --no-freeze --no-digest --no-rollback`. In Harbor, use `--ak terminal_aging=false`, and likewise `terminal_verify`, `terminal_freeze`, `terminal_digest` and `terminal_rollback`. Every intervention is a structured event in the run JSONL:
- `verifier_rejected_finish`
- `freeze_blocked_cmd`
- `rollback_triggered`, which records the reason and whether rollback was enabled; `rollback` is logged when a restore actually happens
- `digest_truncated`
- `aging_evicted`

The `end` event counts them.

## Head-to-head (needs a key)

```
python bench/tb/head_to_head.py --agents soro terminus-2 hermes mini-swe-agent --tasks-file bench/tb/splits/dev.txt -k 5 -n 2 \
    --model gpt-oss-120b --endpoint https://<openai-compatible>/v1 --key-env <ENV VAR NAME> --soro <abs soro>
```

- **Same model and endpoint for every agent.** soro gets `--model` as-is. Every Harbor agent gets `openai/<model>` plus Harbor's shared `--base-url` and `--api-key-name`, which Harbor maps onto each agent's own variables (`OPENAI_BASE_URL` for hermes and mini-swe-agent, `LLM_BASE_URL` for openhands, and so on).
- **Validate before spending.** `--harbor-dry-run` asks Harbor to check every agent's config and print where its model calls would go. A dummy key is enough. Verified 2026-12-09 for soro, terminus-2, hermes, mini-swe-agent, openhands and opencode: all five Harbor agents resolve to the given endpoint.
- **Overrides:** `--agent-model hermes=openai/<other>` changes one agent's model string. `--agent-kwarg hermes:key=value` passes `--ak key=value` to that agent only.
- **Reading the report.** The first agent is the reference. Each other agent gets a paired delta in reward points over shared tasks, with a 95% bootstrap interval over tasks. With 15 tasks, only an interval that excludes 0 is a real difference.
- **Other modes:** `--dry-run` prints the `harbor` commands without running anything. `--report agent=<job dir> ...` rebuilds the report from existing jobs, and `--out file.json` saves it.
- **Cost:** the official protocol is 5 trials per task (`-k 5`), so the 15-task dev split is about 75 trials per agent. Check the provider's tokens-per-minute and per-day limits first: free tiers can't run this.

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
