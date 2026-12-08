# Soro roadmap after week 3 (2026-12-05)

## Where we are
| piece | state |
|---|---|
| `soro proxy` (gateway): lock, guard, WAL, Modes A/B, audit | built and tested (real servers, official SDK) |
| `soro route`: MiniLM shortlist → engine (embed / any LLM / Kev) → gate | built; LLM engine tested against a fake model only |
| `soro run` R0: agent loop over any LLM | built; scripted-model tests only |
| Binaries | 11.2 MB full, 2.86 MB zero-ML |
| Blockers that only the user can clear | HF Space (pause or replace), Claude Code approval, a real model for tests (Ollama or an API key) |

Product shape: **one gateway that every harness plugs into, plus our own harness for local models.** The moat is the cross-harness safety and routing layer, not the agent loop.

---

## Track A: integrations ("works inside every harness")

Ordered by reach × effort. Each integration needs a `soro init <client>` writer, a `soro restore` undo, and a `soro doctor` check.

### A1. Claude Code: plugin, not just an MCP entry (highest value)
A Claude Code plugin can bundle MCP servers, hooks, slash commands, skills and agents. **Verify the current plugin and hook schemas against the docs before building; they change.**

- **MCP server:** the plugin registers `soro proxy` as the user's single MCP endpoint. `soro init claude-code` migrates the existing `mcpServers` entries into `soro.toml` and keeps a backup for `soro restore`.
- **Hooks: the big one.**
  - A `PreToolUse` hook running `soro hook claude-code` gates Claude Code's **built-in tools too** (Bash, Edit, Write, WebFetch), not only MCP tools.
  - It uses the same guard and policy: duplicate destructive Bash commands, writes outside allowed paths, `rm -rf` / `git push --force` patterns, and repeated identical failing commands (no-progress).
  - It returns allow, deny or ask, with a reason the model can read.
  - A `PostToolUse` hook records outcomes into the WAL, so there is a tamper-evident audit trail of everything the agent did.
- **Slash commands / skills:** `/soro-status` (session calls, blocks, lock diffs), `/soro-lock-review`, `/soro-route <request>`.
- **Mode B vs Claude Code's own tool search:** Claude Code already defers MCP schemas. Measure whether Mode B adds anything there. The default is likely Mode A plus Claude Code's tool search, with Mode B for other clients.
- **Done when:**
  - a fresh install takes one command;
  - Claude Code runs 3 real servers through soro;
  - a seeded rug-pull is blocked;
  - a repeated destructive Bash command is stopped by the hook;
  - `soro restore` returns the config byte-for-byte.

### A2. Generic `soro hook` protocol
- One Rust module maps each harness's hook payload (Claude Code, Codex, Gemini CLI, opencode plugins…) to an internal `ActionEvent {tool, args, cwd, session}`, and maps the decision back.
- Policy is shared, so new harnesses cost only an adapter. This is what turns "MCP proxy" into a "safety layer for coding agents".

### A3. MCP-config clients (config writers only; the proxy already works)
| client | integration |
|---|---|
| Cursor, VS Code (Copilot), Windsurf, Zed, Continue, Cline | `mcp.json`-style entry → `soro proxy` |
| opencode | `opencode.json` MCP entry plus an opencode plugin for hook-style gating (check its plugin API) |
| Codex CLI | `config.toml` `mcp_servers` entry; hooks if and where Codex exposes them |
| Gemini CLI, Goose | MCP entry; hooks where available |
| Claude Desktop | MCP entry (stdio) |

- **Compatibility matrix in CI:** each client's config is generated and parsed. Where a client has a headless mode, a smoke run: list tools, then 1 read and 1 duplicate write.

### A4. Framework / SDK users (LangGraph, OpenAI Agents SDK, PydanticAI, Vercel AI SDK)
- Short term: they already speak MCP, so there are docs and examples pointing them at `soro proxy`.
- Medium term:
  - `soro serve --http`: Streamable HTTP transport, so remote and multi-user agents can share one gateway (needs auth plus per-session guard state);
  - `POST /route` and `POST /gate` JSON APIs, so frameworks can call routing and policy without MCP.
- Later: thin Python (PyO3) and Node (napi) bindings over the same crates, only if users ask.

### A5. Distribution
- `curl | sh` and PowerShell installers, Homebrew, `cargo install`, npm wrapper (`npx soro`), GitHub Releases for win/mac/linux × x64/arm64.
- Signed binaries plus checksums.
- `soro models pull minilm` downloads the embedder (about 90 MB) on first use. It is not in the binary.

---

## Track B: harness (`soro run`)

| stage | contents | done when |
|---|---|---|
| **R0 finish** | real-model run: Ollama Qwen3-8B plus one API model | 10 multi-step tasks on the 3 real servers, 0 unconfirmed writes, JSON/tool-call compliance and latency reported |
| **R1 reliability** | hash-chained run log (reuse WAL); `--resume <id>`; `[run.verify]` read-back after writes; per-step summarising compaction (a cheap model summarises old results); retry/backoff on model errors | kill -9 mid-run, resume, no duplicate write |
| **R2 orchestration** | planner/executor roles on different models; sub-agents (each step a bounded child loop, results summarised upward); Kev as per-step router (`[router] engine = soro-http`); parallel read-only tool calls | planner + small executor beats the small model alone on SoroBench-Agent |
| **R3 interfaces** | `soro run --serve` (OpenAI-compatible `/v1/chat/completions` facade: any chat UI or framework can use "model + soro tools + gate"); TUI (ratatui) with live approve/deny; `soro run --mcp` (expose the harness itself as one MCP tool `soro_delegate(task)`, so Claude Code can hand sub-tasks to a cheap local model under soro's gate) | Claude Code delegates a sub-task to a local model through soro, and the write is approved in Claude Code |
| **R4 evaluation** | SoroBench-Agent: 50 multi-step tasks over the 5-server catalog, written by people who have not seen the schemas; metrics: success, steps, tokens, unconfirmed or wrong writes, wall time; compare all-tools-in-context vs soro shortlist, and small model vs small model + Kev | publishable table |

- **Reasoning:** keep model-native thinking. The harness value is bounding, verification and safe pauses, not CoT prompting.
- **Optional:** a "reflect" step after failed verifications, and a "self-check" by a second model before risky writes. Both are measured, not assumed.

---

## Track C: Rust core

1. **Performance**
   - Rust MiniLM indexing takes 10 s on this CPU: try candle `mkl`/`accelerate`, batch sizes and thread settings; keep the disk cache.
   - Measure proxy overhead per call (target < 1 ms without routing).
2. **Policy engine**
   - Move the gate and guard rules to a declarative `[policy]` (per tool and server: allow, ask or deny; path and argument patterns; rate limits; time windows).
   - Shared by proxy, route, hooks and run. Add a `soro policy test` dry-run against recorded traces.
3. **Trust (v0.5)**
   - `is_mutation` classifier for unannotated tools: start with the Kev head via soro-http, distil later.
   - Lookalike/shadowing detection across servers (same names, near-duplicate descriptions).
   - Tool-description injection scanner, run on lock updates.
4. **Transport and lifecycle**
   - Streamable HTTP; upstream restart and backoff.
   - Proxy upstream `resources`/`prompts`.
   - Optional `list_changed` relay behind a flag, off by default.
5. **Observability:** OpenTelemetry export of trace and WAL; `soro report` (per-session summary of calls, blocks, tokens saved).
6. **Quality:** cargo-fuzz on JSON-RPC parsing and `parse_llm_choice`; property tests for guard and lock; CI on 3 OSes; e2e suites in CI with the fake servers.

## Track D: model (Kev-R2)
- **Distil Kev-0.8B/4B into a late-interaction (ColBERT-style) student** with relevance, `is_mutation` and `missing_required` heads, plus more hard no-tool rows for abstention.
- Tool token vectors are cached per session. The CPU query costs about the same as MiniLM.
- **Target:** keep Kev's confuser advantage (18/20 vs MiniLM's 11/20) at CPU latency, and improve abstention from 5/10.
- Runs on Kaggle/GPU. The spec is to be written.

## Track E: credibility and research
- HF Space: pause it, or replace `app.py` with the real model (Kev-0.8B on ZeroGPU, or the Rust MiniLM + gate).
- SoroBench v1: requests written without seeing the schemas; publish v0 only as a regression suite.
- The safety result (0 wrong mutations / 0 out-of-catalog executions under the gate) is worth writing up once it is replicated on v1 and with real LLM engines.

---

## Suggested next 6 weeks
| week | Track A | Track B | Track C/D/E |
|---|---|---|---|
| 4 | **Claude Code plugin + `soro hook` (A1/A2)**, `soro init/restore/doctor` for Claude Code | R0 finish (real model) | user: Space + approval |
| 5 | Cursor / VS Code / opencode / Codex config writers + compatibility matrix | R1 resume, verify, hash-chained log | declarative `[policy]` |
| 6 | Installers + release CI (v0.9 preview) | R1 compaction | trust: shadowing + injection scan |
| 7 | `soro serve --http`, `/route` and `/gate` APIs | R2 planner/executor, sub-agents | Kev-R2 distillation spec + Kaggle run |
| 8 | docs, examples for LangGraph / OpenAI Agents SDK | R3 `soro_delegate` MCP tool, `--serve` facade | SoroBench v1 collection |
| 9 | **v1.0 launch: gateway + hooks + plugin** | R4 SoroBench-Agent | write-up |

**Decisions needed from the user:**
1. Lead with the Claude Code plugin plus hooks in week 4 (recommended), or with broad client coverage.
2. Real-model access for R0: Ollama locally, or an API key.
