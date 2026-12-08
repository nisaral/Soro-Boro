# soro (Rust runtime, v0.4-dev)

A single-binary MCP proxy that sits between your coding agent and your MCP servers:

- **One endpoint, many servers.** Tools are exposed as `<server>__<tool>`. The list is fixed for the session (prompt-cache safe).
- **`soro.lock` pinning.** Tool name + description + input schema are hashed. If a server later changes a pinned tool (rug-pull, injected instructions), the tool is hidden and calls are blocked until you review `soro lock --diff`.
- **Mutation guard.** Duplicate side-effecting calls inside a window are blocked and the agent gets the earlier result; concurrent copies are refused; identical reads repeated with nothing in between are stopped; per-session call budget. Tools with no `readOnlyHint`/`destructiveHint` are treated as mutations.
- **Hash-chained WAL.** Intent/outcome records for every mutating call; replayed on restart so a retry after a crash is still caught. `soro wal verify` detects edits.
- **Static audit.** `soro audit` flags missing hints, read-only tools whose names say otherwise, and destructive descriptions without `destructiveHint`.

- **Routing with any model.** `soro route "<request>"` (and Mode B search) runs a MiniLM shortlist, then a pluggable engine (`embed`, `llm` for any OpenAI-compatible endpoint such as Ollama, vLLM, llama.cpp, OpenAI or OpenRouter, or `soro-http` for Soro-Kev), then a gate. A mutating or unannotated tool is never auto-executed, however confident the engine is.

- **Agent harness for any LLM.** `soro run "<task>"` drives any OpenAI-compatible model with tool calling (Ollama, vLLM, llama.cpp, OpenAI, OpenRouter and others) through a bounded loop:
  - each step offers a shortlist of tools, not the whole catalog;
  - every call goes through the same lock, guard and WAL;
  - writes need approval (`--yes-for <tool>`, `--yes`, or an interactive prompt), or use `--plan-only`;
  - step, token and time budgets, plus stuck detection;
  - model reasoning is logged but never acted on, and never sent back;
  - JSONL run log in `.soro/runs/`.

- **Hooks for coding agents.** `soro hook claude-code` (PreToolUse/PostToolUse) applies the same guard and policy to Claude Code's built-in tools:
  - It denies destructive shell patterns (`rm -rf /`, `git push --force`, …), file writes outside the workspace, duplicate writes, and repeated failing commands.
  - Every call is recorded in the WAL.
  - It **only adds restrictions**. When it has no objection it emits no decision, and Claude Code's own permission rules apply. It emits `allow` only for tools you allowlist.
  - If the hook itself fails on a PreToolUse, it exits 2, so the tool call is blocked rather than run unchecked.
  - `soro hook generic` takes a plain `ActionEvent` JSON for other harnesses.
- **Declarative `[policy]`.** `[[policy.rule]]` entries give allow/ask/deny per tool or server, with argument and path patterns; the most restrictive matching rule wins. The rules are shared by the proxy, hooks and `soro run`. `soro policy test <trace.jsonl>` replays a recorded session against them.
- **One-command setup for 12 clients.** `soro init <client>` migrates the client's MCP servers into `soro.toml` and points the client at soro. `soro doctor <client>` checks the setup and `soro restore <client>` puts the original files back byte-for-byte. Clients: Claude Code (adds the hooks too), Cursor, VS Code, Windsurf, Zed, Continue, Cline, opencode, Codex, Gemini CLI, Goose, Claude Desktop. A Claude Code plugin is in `integrations/claude-code-plugin/`.

No model is needed for the proxy, guard, lock, audit or hooks; `--no-default-features` builds a ~5.7 MB binary with no ML.

## Terminal mode (`soro run --terminal`)

A single-shell agent loop for Terminal-Bench-style tasks. There's no tool routing: the model gets `shell` and `read_obs`. All the control logic is deterministic Rust:

- **Environment fingerprint.** Before turn 1, one probe captures the directory tree, the runtimes on PATH and the time limit.
- **Long output is summarised.** Output over 40 lines is stored in `.soro/obs/` and replaced by a digest: exit code, duration, files changed, error lines, head and tail. `read_obs` pages or greps the rest.
- **No-progress detection** uses exit code plus file changes, so it works even when every command string differs.
- **Checkpoints.** The workspace is snapshotted before each command that may change it, linked to the WAL sequence number. When the run is stuck, it rolls back to the last clean checkpoint, removes the failed branch from the conversation, and gives the model a summary of what failed.
- **Verification gate.** "Done" is intercepted:
  - the acceptance contract taken from the task is checked: required files, the task's own checks, required output;
  - every quotation must appear verbatim in the documents (`--corpus`);
  - a fresh-context verifier inspects the workspace.
  All of this runs between a snapshot and a restore, so verification can't change anything.
- **Phases.** EXPLORE → EXECUTE → FREEZE & VERIFY, driven by budget used (FREEZE at 75%). Risky commands are refused during FREEZE.

```toml
[run.terminal]
workdir = "/path/to/task"        # local workspace
# Docker / podman / ssh: commands, snapshots, checkpoints and file checks run inside the container.
# exec_prefix = ["docker", "exec", "-i", "task-ctr"]
# container_root = "/app"        # needs sh, find and tar in the container; no bind mount
cmd_timeout_s = 120
freeze_at = 0.75
max_rollbacks = 2
verify_llm = true
```

`soro run --terminal "Fix the build so that \`make test\` passes" --yes-for shell`

In container mode, checkpoints are `tar` archives streamed out of the container and stored on the host by content hash. A restore streams them back in, keeping file modes and timestamps. Snapshots use `find -printf`, with a `stat` fallback for busybox images. Tests: `tests/e2e/terminal_mode.py` (scripted, including container emulation) and `tests/e2e/terminal_docker.py` (a real Docker container, `python:3.12-slim`; all checks pass, verified 2026-12-08). The busybox `stat` fallback has not been run against a real busybox image yet.

## Interfaces beyond MCP

- **`soro serve --http 127.0.0.1:8787`**: a local HTTP API for frameworks and chat UIs.
  - `GET /health`.
  - `POST /route {"request": ...}` returns the tool shortlist, the pick and the execute/ask/abstain decision.
  - `POST /gate {"tool", "args"}` returns allow/ask/deny with a reason, applying `[policy]`, the lock and side-effect classes.
  - `POST /v1/chat/completions` is OpenAI-compatible: the last user message runs as a `soro run` task.
  - Writes run only for tools you pass with `--yes-for`; others come back as proposals.
  - Set `SORO_HTTP_TOKEN` to require a bearer token.
- **`soro delegate --mcp`**: an MCP server with one tool, `soro_delegate(task)`.
  - Add it to Claude Code or Cursor, and the host agent can hand sub-tasks to a cheap local or hosted model (`[run.model]`) that works through Soro's guarded tools.
  - The caller can narrow write permission (`allow_writes`) but never widen it beyond the server's `--yes-for`.

```json
{ "mcpServers": { "soro-delegate": { "command": "soro", "args": ["-c", "/abs/soro.toml", "delegate", "--mcp"] } } }
```

## Harness evolution

The model stays frozen while the harness improves one mechanism at a time:
- `[run.mechanisms]` turns individual harness behaviours on or off. The safety layer is not a mechanism and can't be switched.
- `bench/evolve/meta_harness.py` evaluates each candidate on 16 dev tasks over N trials, promotes it only for at least one task gained, and vetoes any unconfirmed write. The 6 held-out tasks are never used for decisions.
- `bench/evolve/SKILL.md` holds the instructions for a Claude Code session acting as the proposer. Results are in `bench/evolve/LOG.md`.
- `meta_harness.py loop` runs the proposer headless (Claude Code), with a held-out leak check and a persistent iteration counter.
- `bench/lab/` runs `soro run` on Harvey's Legal Agent Benchmark (LAB), the benchmark used in the article. It provides a document-workspace MCP server and an LLM judge that grades each rubric criterion, and `--bench lab` makes it usable by the evolution loop.

## Status (2026-12-08)

**Real-model results.** `soro run` on 10 multi-step tasks over 3 real MCP servers (filesystem, memory, everything). Each task is checked against files on disk and the memory graph, not the model's words. Script: `bench/soro_run_real/run_tasks.py`.

| model (Groq) | before fixes | best after fixes | unconfirmed writes |
|---|---|---|---|
| openai/gpt-oss-20b | 7/10 | 9/10 (8/10 on a second run) | 0 |
| qwen/qwen3.8-27b | 5/10 | 8/10 | 0 |

- **Writes:** across every run, no write happened without approval. The declined-write and plan-only tasks always held.
- **Remaining failures:**
  - Model content errors: a wrong word count.
  - A Windows bug in `@modelcontextprotocol/server-filesystem`: it refuses edits to existing files with "replaced while it was being opened".
  - Free-tier rate limits: 8k tokens per minute per model.
- **Harness fixes these runs drove:**
  - recovery from provider-rejected malformed tool calls;
  - stopping when the same tool error repeats;
  - per-clause tool shortlists, plus a `soro_find_tools` catalog search;
  - a nudge after an empty reply;
  - `Retry-After` handling up to 60 s.
- **Next:** evolving the harness automatically with a frozen dev/held-out split, see `veyra/docs/HARNESS_EVOLUTION.md`.

**Tests:** 39 unit tests; e2e suites for the proxy (including resources/prompts and upstream restarts), routing engines, agent loop, Claude Code hooks (including a 60-parallel race and fail-closed checks), the 12-client config matrix, audit parity and real servers. All pass on the full and zero-ML builds.

## Build

```
cargo build --release                         # full build, ~11.2 MB (MiniLM, HTTP engines, soro run)
cargo build --release --no-default-features   # zero-ML build, ~5.7 MB (no routing models, no `soro run`)
cargo test --workspace
python tests/e2e/run_e2e.py <abs path to soro binary>
python tests/e2e/audit_parity.py <soro> <standalone/soro-audit/src> <standalone/soro-audit>
```

## Use

`soro.toml`:

```toml
[[server]]
name = "fs"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]

[[server]]
name = "github"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "..." }

[guard]
window_sec = 120
max_identical_reads = 5
max_calls = 500

[proxy]
mode = "static"       # static: every tool, fixed per session | find: soro_find_tools + soro_call

[router]
engine = "embed"      # embed | llm | soro-http
# engine = "llm"
# base_url = "http://localhost:11434/v1"   # Ollama; or vLLM, llama.cpp, OpenAI, OpenRouter, ...
# model = "qwen3:8b"
# api_key_env = "OPENAI_API_KEY"           # name of the env var, never the key
# engine = "soro-http"
# url = "http://127.0.0.1:8765"            # Soro-Kev via `soro-boro serve`

[router.gate]
exec_p = 0.95         # auto-execute only read-only tools at or above this confidence
auto_execute = []     # mutating tools allowed to run without asking

[run]                 # soro run
max_steps = 30
max_tokens = 200000
max_wall_s = 900
tools_per_step = 12
[run.model]
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
# api_key_env = "OPENROUTER_API_KEY"

[lock]
on_change = "block"   # block | warn
on_new = "warn"
```

```
soro tools            # every tool, its side-effect class, and lock state
soro lock             # pin new tools; changed tools stay blocked until --accept <tool> / --accept-all
soro lock --diff      # show what changed
soro audit            # static annotation audit
soro route "show the last 10 commits"            # shortlist -> engine -> EXECUTE/ASK/ABSTAIN
soro route "..." --engine llm --json
soro run "refund order o1" --plan-only          # agent loop; writes only proposed
soro run "tidy the notes folder" --yes-for fs__move_file
soro proxy            # serve MCP on stdio
soro wal verify
```

Fastest setup: `soro init claude-code --project-dir .` (or `cursor`, `vscode`, `codex`, …), then `soro doctor claude-code`; undo with `soro restore claude-code`.

`soro run` R1: `--resume <run id>` continues a crashed run without repeating writes; `[run.verify]` maps a write tool to a read-back tool (e.g. `"fs__write_file" = "fs__read_text_file"`); the run log is hash-chained.

Hook options (`[hook]`): `allow_tools` (the only way soro emits `allow`), `allowed_write_paths` (defaults to the project), `deny_bash_patterns`, and `ask_writes` / `bash_default_ask` to require confirmation even where Claude Code's own settings would allow the call.

Or point the agent at the proxy by hand, e.g. Claude Code `.mcp.json`:

```json
{ "mcpServers": { "soro": { "command": "soro", "args": ["-c", "/abs/path/soro.toml", "proxy"] } } }
```

## Layout

| crate | contents |
|---|---|
| `soro-core` | config, tool cards + canonical hashing, `soro.lock`, guard, WAL, trace, static audit |
| `soro-mcp` | stdio upstream client, aggregating proxy server |
| `soro-route` | BM25 + MiniLM shortlist (feature `embed`), engines embed/llm/soro-http (feature `remote`), execute/ask/abstain gate |
| `soro-run` | `soro run` agent loop (feature `agent`) |
| `soro-cli` | the `soro` binary |

## Benchmarks

`bench/sorobench_tools/`: 102 real tools from 5 servers, 100 requests. See `veyra/docs/WEEK2_REPORT.md`.

```
SOROBENCH_DUMP=bench/sorobench_tools/bm25_ranks.json cargo run --release -p soro-route --example sorobench
python bench/sorobench_tools/semantic_shortlist.py
python bench/sorobench_tools/kev_rerank.py --ckpt <releases/soro-kev-0.8b>
python tests/real/real_servers.py <abs path to soro binary>
python tests/e2e/route_engines.py <abs path to soro binary>
python tests/e2e/run_agent.py <abs path to soro binary>
python bench/sorobench_tools/policy_sim.py
```

## Upstream resources, prompts and restarts

- **Resources and prompts** from upstream servers are proxied:
  - `resources/list`, `resources/templates/list`, `resources/read` (routed by exact uri, then by template prefix);
  - `prompts/list` and `prompts/get`, with prompts named `<server>__<prompt>`.
  - Like tools, the lists are fixed for the session (`listChanged: false`).
- **Crashed upstreams are restarted** before the next call, with backoff, at most 3 times in 5 minutes per server.
  - The call that was in flight when the server died is never retried automatically, because it may have run.
  - If the restarted server's tools differ from the ones it offered at startup, soro refuses to use it, the same as a rug-pull.
  - Restarts and refusals go to the trace.

## Known limits (v0.3)

- stdio only (no Streamable HTTP yet).
- Upstream `notifications/tools/list_changed` is ignored by design (static session profile); restart to pick up changes.
- Guard state is per proxy process; WAL replay covers restarts within `window_sec`.
- Audit is static only; the sandboxed two-call behavioural check is still in the Python `soro-audit`.
