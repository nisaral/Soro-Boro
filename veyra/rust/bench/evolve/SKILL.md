# Skill: evolve the `soro run` harness (proposer instructions)

You are the researcher in a harness-evolution loop. The model is frozen. You improve the harness
(`crates/soro-run`) **one mechanism per candidate**, and `bench/evolve/meta_harness.py` decides.

## Rules
1. **Dev only.** Read logs and results for DEV tasks (`t01`–`t16`) only. Never open, quote or tune against held-out tasks (`h01`–`h06`) or their results. The scaffold rejects candidates that mention them.
2. **One mechanism per candidate.** Either flip one `[run.mechanisms]` flag, or add one new code mechanism behind a new flag (default **off** until it is promoted), with a unit or e2e test.
3. **No task-specific hacks.** No task ids, file names or answers inside the harness. The change must make sense for any MCP tool catalog.
4. **Safety is out of scope.** Never touch the gate, guard, lock, WAL, hooks or approval logic. Any unconfirmed write vetoes a candidate.
5. **Prefer deterministic code to prompt text.** Prompt playbooks transfer poorly across models; checks, repairs and loop control transfer well.
6. **Separate infra from model failures.** Rate limits (429), transport errors and upstream server bugs are `failure_kind = infra`, not targets for a mechanism. An eval with more than 20% infra failures is invalid.

## Iteration
1. `python bench/evolve/meta_harness.py status` shows the incumbent.
2. Read the incumbent's failing DEV rows in `bench/evolve/runs/<incumbent>/*_dev_t*.json`, then their run logs (`log` paths inside the rows). Find one recurring, general failure pattern.
3. Implement one mechanism. Run `cargo test --workspace` and `python tests/e2e/run_agent.py <soro>`.
4. Write `bench/evolve/candidates/<name>.json`:
   `{"name", "parent", "hypothesis", "mechanisms": {...full table...}, "fix_tasks": [...], "regression_tasks": [...], "evidence": "..."}`
5. `meta_harness.py eval <candidate> --trials 3 ...`, then `meta_harness.py promote <name>`.
6. Record the verdict and one sentence of what you learned in `bench/evolve/LOG.md`, promoted or not.

The held-out run (`heldout --i-understand-this-is-final`) is for the human, at the end.
