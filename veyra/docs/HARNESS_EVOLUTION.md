# Evolving the `soro run` harness (plan, 2026-12-08)

Inspired by Joel Niklaus, "Don't Train the Model, Evolve the Harness" (HF Space, 2026). In that work:
- the model was frozen;
- a Claude proposer added one harness mechanism per iteration;
- a plain scaffold re-scored each candidate on a frozen dev set and promoted it only if it beat the incumbent by 1 point;
- a 100-task held-out set was never read.

Result: 63.4% → 80.1% pooled on held-out tasks. The gains came mostly from deterministic code: I/O discipline and tool-call JSON repair. Prompt playbooks transferred poorly across models.

## Why it fits Soro
- Our first real-model runs on Groq already showed the same pattern. Five harness mechanisms, all code, were each found from a real failure:
  - malformed tool-call recovery;
  - same-error stuck detection;
  - per-clause shortlist;
  - `soro_find_tools`;
  - empty-turn nudge.
- Together they took Qwen from 5/10 to 8/10 and gpt-oss-20b from 7/10 to 9/10, with no model change.
- Soro's safety layer (gate, guard, lock, WAL) is a fixed constraint the loop can never touch. So a search can only make the agent more capable, never less safe.

## What to adapt
| their piece | Soro version |
|---|---|
| frozen model | per-run `[run.model]`; evaluate on 2+ open models (gpt-oss-20b, Qwen) so wins transfer |
| frozen dev / held-out split | `bench/soro_run_real` grows to ~40 dev tasks plus ~40 held-out tasks (SoroBench-Agent); a scaffold check rejects any candidate whose diff or logs touch the held-out file |
| one mechanism per candidate | harness mechanisms become named, toggleable modules in `soro-run` (`[run.mechanisms]`), so a candidate is a config plus a small code diff |
| blended score, `min_delta` | `score = success_rate − 0.005·Mtokens`, **hard-fail on any unconfirmed write**; promote if Δ ≥ 1 task averaged over 3 trials |
| fix/regression evidence | each candidate names the tasks it fixes and must not regress others; replay over stored run logs (`.soro/runs/*.jsonl`) for deterministic fixes |
| proposer | a Claude Code session with a `SKILL.md`: read failing run logs, propose one mechanism, write `pending_eval.json` |
| infra-vs-model failures | already learned: rate limits (429) and upstream server bugs must be classified separately (`status=error` vs `fail`). Record them in a `failure_kind` field |

## Next mechanisms to try (from our failure logs)
1. **Tool-call JSON repair** before sending results back: fix trailing commas and unquoted keys locally instead of a provider round-trip.
2. **Deliverable check**: when a task names an output file, verify it exists after the run (read-back, generalising `[run.verify]`).
3. **Upstream-error classifier**: treat errors like "Refusing to write … replaced while being opened" as environment failures, and tell the model to stop.
4. **Rate-limit pacing**: read `x-ratelimit-remaining-tokens` and wait proactively instead of eating 429s.

## Cost note
Their eval cost was $120–160 per 100-task run (with an LLM judge). Ours uses state checks, not a judge, and runs on free-tier Groq. The binding constraint is the 8k tokens/minute limit per model, not money.

## Status (2026-12-08, evening)

Built from the article, offline-tested:
- **Mechanisms** (default off until evaluated): `deliverable_landing`, the article's largest single gain, and `loop_break` for A/B call cycles. Candidate files exist for both.
- **Scaffold:**
  - the article's blended score with criterion-level rows;
  - trials with more than 20% infra failures are dropped from scoring;
  - `digest` (history and failing logs for the proposer);
  - `touched` (held-out leak check on transcripts);
  - `loop` (headless Claude Code proposer, auto-resume, persistent counter);
  - `--bench real|lab`.
- **LAB adapter** (`bench/lab/`): workspace MCP server, runner plus per-criterion judge, split maker. The e2e test is `tests/e2e/lab_adapter.py`.

Not yet done:
- No real LAB numbers: this needs the harvey-labs data (to be cloned), an agent model with enough quota, and a judge key.
- The causal-replay validation from the article is not implemented. Our checks are file-state checks, so a re-run is the replay.
- Harvey has no public LAB leaderboard yet. Terminal-Bench 2 is the public harness leaderboard used by the Meta-Harness paper. It needs Docker, a shell tool for the agent, and a Harbor adapter.
