# `soro run`: the agent harness for any LLM (design, 2026-12-05)

## Two layers, one workspace
| layer | command | who uses it | owns |
|---|---|---|---|
| 1. gateway (shipping now) | `soro proxy`, `soro route`, `soro audit` | Claude Code, Cursor, opencode, LangGraph, your own agent | tool discovery, `soro.lock`, routing, gate, guard, WAL |
| 2. harness (this doc) | `soro run` | anyone driving Ollama / vLLM / llama.cpp / OpenRouter / OpenAI / Anthropic-compatible models without a coding-agent host | the LLM loop, reasoning, planning, sub-agents, memory/compaction, budgets |

- Layer 2 calls Layer 1 **in-process**, through the same `ProxyState::call_tool` path.
- So every tool call from the harness gets the same lock check, guard, WAL and mutation gate as calls from Claude Code. No model's reasoning can bypass it.
- Layer 1 never runs an LLM loop. MCP leaves the loop to the host, and server-side sampling is deprecated.

Sequencing: the v1.0 launch is Layer 1. `soro run` is built on the same crates right after, with a first slice possible sooner.

## What makes a harness worth using (not "think step by step" prompts)
Models already reason natively, through thinking tokens or `reasoning_content`. The harness:
- **keeps that reasoning visible in the trace;**
- **never parses it as an action;**
- **strips it from the context it sends back** (or keeps a summary) to save tokens.

What the harness itself must provide:

1. **A bounded loop.**
   - Step, token, wall-clock and cost budgets.
   - **Stuck detection:** the guard's no-progress signal, repeated identical plans, oscillation between two tools.
   - When stuck, a forced "summarize and ask the user".
2. **Writes pause for confirmation.**
   - The gate's ASK becomes a real pause: an interactive prompt, or a `--yes-for <tool>` allowlist.
   - `--plan-only` runs reads and proposes the writes.
3. **Deterministic verification.**
   - After a mutation, an optional read-back check (e.g. `git_status` after `git_commit`, `read_text_file` after `write_file`), declared per tool in `soro.toml`.
4. **Tools selected per step, not dumped.**
   - Each step gets the MiniLM/Kev shortlist (k ≈ 8–16) for the current sub-goal, not 100+ schemas. That cuts tokens about 6× (19k vs 3k on SoroBench).
5. **Context management.**
   - Rolling compaction of old tool results (keep result hashes and summaries).
   - A pinned task statement.
   - Thinking stripped from history.
6. **Plan → execute with sub-agents.**
   - An optional planner model (e.g. a reasoning model) writes a step list.
   - A cheaper executor model (or Kev routing plus a small model for arguments) carries out the steps.
   - Each step is its own bounded loop. Results flow up as summaries.
7. **Durable, replayable runs.**
   - The run log (`.soro/runs/<id>.jsonl`) holds messages, thinking, tool calls and gate decisions.
   - Hash-chained like the WAL.
   - `soro run --resume <id>` continues after a crash. Duplicate mutations stay blocked by the WAL.
8. **Pluggable models per role.**
   - `planner`, `executor`, `router` (Kev / embed / llm), `summarizer`, each any OpenAI-compatible endpoint.
   - Reuses the `engine::LlmConfig` client: thinking stripping, timeouts, fallbacks.

## Config sketch
```toml
[run]
max_steps = 30
max_tokens = 200_000
max_wall_s = 900
confirm = "writes"            # writes | all | none (none requires --yes)

[run.models.planner]          # optional; without it the executor plans inline
base_url = "https://openrouter.ai/api/v1"
model = "some-reasoning-model"
api_key_env = "OPENROUTER_API_KEY"

[run.models.executor]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"

[run.verify]
"git__git_commit" = "git__git_status"
"fs__write_file" = "fs__read_text_file"
```

## Status (2026-12-05): R0 built (`crates/soro-run`, `soro run`)
Done:
- Single-model loop over OpenAI tool calling.
- Per-step shortlist plus tools already used.
- In-process gateway calls (`ProxyState::call`).
- Write approval (`--yes-for`, `--yes`, interactive prompt; non-interactive = deny) and `--plan-only`.
- Step, token and time budgets.
- Stuck detection: the same call 3× in a row, or a guard no-progress signal, triggers a warning, then a stop.
- Reasoning (`reasoning_content` and inline `<think>`) logged and stripped from history.
- Older tool results cut harder in context.
- JSONL run log.

Tests: `tests/e2e/run_agent.py` passes 15/15 with a scripted model.
- A declined write never reaches the upstream or the WAL.
- An approved write goes through the WAL, and a second run's duplicate is blocked by the guard.
- Plan-only works; stuck and budget stops work; tokens are counted.

**Not yet:** a run with a real local or API model (the R0 done-criterion, 10 multi-step tasks); hash-chaining the run log; `--resume`; `[run.verify]`; planner/executor (R1/R2).

## Build order
1. **R0 (about 1 week):** single-model ReAct loop over the OpenAI tool-calling format.
   - Tools come from the Layer-1 shortlist, and calls go through `call_tool`.
   - Budgets, stuck detection, write confirmation, run log, thinking stripped and kept in the trace.
   - Done when it completes 10 multi-step SoroBench-style tasks on the 3 real local servers with a local model, with 0 unconfirmed writes.
2. **R1:** compaction, `--resume`, per-tool verification.
3. **R2:** planner/executor split and sub-agents; Kev as the per-step router.
4. **R3:** "SoroBench-Agent", a multi-step task suite. Compare Soro-harness plus a small local model against the same model with all tools dumped in context: success, tokens, unconfirmed writes.

## Risks
- **Competing with mature harnesses** (Claude Code, opencode, LangGraph). Position `soro run` as "a safe local-model agent with a firewall built in", not as a general framework.
- **Tool-calling quality of small local models** varies. Per-step shortlists plus Kev routing are the mitigation, measured in R3.
- **Real-model smoke test still pending** for the `llm` engine. Needs Ollama or an API key from the user.
