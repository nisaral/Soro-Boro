# Soro: master plan and guide (2026-12-06)

This one document covers:
- what Soro is;
- everything built so far, with the file locations;
- how to build, test and use it;
- the full plan for the gateway, harness and Rust core;
- how to turn it into a strong open-source project.

Detailed docs it summarises: [SORO_RUNTIME_PLAN.md](SORO_RUNTIME_PLAN.md), [WEEK1](WEEK1_REPORT.md) / [WEEK2](WEEK2_REPORT.md) / [WEEK3](WEEK3_REPORT.md) reports, [SORO_RUN_HARNESS.md](SORO_RUN_HARNESS.md), [SORO_ROADMAP.md](SORO_ROADMAP.md).

---

## 1. What Soro is (one paragraph)

**Soro is a single downloadable binary that sits between any AI agent and its tools.** It has two layers.
- **The gateway (`soro proxy`)** is one MCP endpoint in front of all your MCP servers. It provides:
  - pinning of tool definitions (stops rug-pulls);
  - blocking of duplicate or runaway side effects;
  - a tamper-evident log of every write;
  - routing that picks the right tool out of hundreds;
  - a gate that never auto-runs a write.

  It works with Claude Code, Cursor, opencode, Codex, LangGraph and any other MCP client.
- **The harness (`soro run`)** is its own agent loop for any OpenAI-compatible model (Ollama, vLLM, llama.cpp, OpenRouter, OpenAI…). It is bounded, pauses for approval before writes, and logs everything. It calls the gateway in-process, so no model can bypass the safety layer.

The routing engine can be MiniLM (built in), any LLM, or our open model **Soro-Kev**.

**Positioning:** "the firewall and router for agent tool calls". It is not another agent framework. The moat is the cross-harness safety and routing layer.

---

## Status update (2026-12-07)

**Landed in `1532bfa` (user):**
- `soro hook claude-code` / `generic` (A1/A2);
- `[policy]` with most-restrictive-wins and `soro policy test` (C2);
- `soro init/doctor/restore` for 12 clients with a CI matrix (A3);
- Claude Code plugin skeleton;
- `soro run` R1: `--resume`, `[run.verify]`, hash-chained run log.

**Review and hardening (this session):**
1. **Parallel hooks crashed and corrupted the WAL.** With 40 concurrent hook calls (Claude Code runs tool calls in parallel), 31 crashed and `wal verify` failed. Each writer used a stale chain tail. Fixed in `Wal::append`: a sidecar `.lock` file, the tail re-read under the lock, one write per record, and readers take a shared lock. This also covers the proxy and hooks sharing one WAL.
2. **Hooks failed open.** Any error exited 1, which Claude Code treats as non-blocking, so the tool ran unchecked. PreToolUse errors now exit 2 (blocked, reason on stderr); PostToolUse errors exit 1.
3. **Hooks widened permissions.**
   - Read-only tools (including WebFetch) got `permissionDecision: "allow"`, which skips Claude Code's own permission prompt.
   - Bash and unknown tools always got `ask`, overriding users' allowlists, with a prompt on every MCP call and TodoWrite.
   - Now Soro emits **no decision** unless it objects (Defer). It emits `allow` only for `[hook] allow_tools` or a `[policy]` allow. Stricter modes are opt-in: `ask_writes`, `bash_default_ask`.
4. **`soro init` wrote `\\?\C:\…` paths into hook commands.** Shells mangle that prefix; with fail-closed hooks, every call would have been blocked. Fixed with prefix-free canonical paths and shell-neutral quoting (forward slashes); verified under Git Bash and PowerShell.

**Tests now:** 38 unit tests; e2e run 19, route 13, run_agent 21, hook 19 (adds defer, fail-closed and a 60-parallel race), client matrix 14; audit parity and real servers all passing on both builds.

**Open items:**
- Zero-ML binary is 5.7 MB (was 2.86 MB; target < 5 MB).
- `cargo clippy` isn't installed in this toolchain.
- Hook pattern denial is substring-based (`rm -r -f /` variants, scripts, aliases get past it). Document it as a tripwire, not a sandbox.
- Real-model `soro run` test still pending: no Ollama or API key on this machine. LM Studio's `lms` is installed but no server is running.
- Repo extraction for open source (§6.1) not started.

## 2. What is already done

### 2.1 Timeline (all on branch `upp-p0`)
| commit | week | delivered |
|---|---|---|
| `d1244f1` | 1 | Rust workspace; MCP stdio proxy; `server__tool` namespacing (≤64 chars); `soro.lock` pinning; mutation guard; hash-chained WAL; static audit |
| `60e21ff` | 2 | Real-server checks via the official MCP SDK; SoroBench-Tools v0 (102 tools / 5 servers / 100 requests); Mode B (`soro_find_tools` + `soro_call`) |
| `1663137` | 3 | Pluggable routing engines (embed / llm / soro-http); Rust MiniLM (candle) with embedding cache; execute/ask/abstain gate; feature-gated builds |
| `5426311` | 3+ | LLM engine hardened for reasoning models (`<think>` stripping, timeout → ASK fallback); harness design doc |
| `ed67145` | R0 | `soro run`: bounded agent loop over any OpenAI-compatible LLM |
| `14032ab` | n/a | Roadmap |

### 2.2 Features that work today
**Gateway**
- One MCP endpoint aggregating N stdio servers. The tool list stays fixed per session, which keeps prompt caches valid.
- `soro.lock`: hashes each tool's name + description + schema.
  - A changed tool is hidden and blocked until `soro lock --diff` / `--accept <tool>` / `--accept-all`.
  - New tools trigger a warning, or a block if configured.
- **Guard**
  - Duplicate mutations inside a window are blocked, and the agent gets the earlier result, labelled as a replay in `_meta["soro/guard"]`.
  - Concurrent identical calls are refused (in-flight dedupe).
  - Identical reads repeated with no progress are stopped.
  - Per-session call budget.
  - Tools with no annotations are treated as writes.
- **WAL:** intent/outcome records, hash-chained.
  - `soro wal verify` detects edits.
  - Replayed on restart, so a retry after a crash is still caught.
  - Arguments are never stored; results are stored as a hash by default.
- `soro audit`: missing hints, misleading read-only names, destructive descriptions without `destructiveHint`.
- Two modes: Mode A lists every tool; Mode B offers two tools, for huge catalogs.

**Routing (`soro route`)**
- BM25 / MiniLM shortlist → engine → gate.
- Engines:
  - `embed`: cosine;
  - `llm`: any OpenAI-compatible endpoint; reasoning is stripped; timeout or error → ASK;
  - `soro-http`: Soro-Kev via `soro-boro serve`.
- The gate never auto-executes a mutating or unannotated tool. Reads need confidence ≥ 0.95.

**Harness (`soro run`, R0)**
- Single-model ReAct loop over OpenAI tool calling.
- Each step offers a shortlist of tools (`tools_per_step`), not the whole catalog.
- Every call goes through the gateway: lock, guard, WAL.
- Write approval: `--yes-for <tool>`, `--yes`, an interactive prompt (non-interactive means deny), or `--plan-only`.
- Step, token and wall-clock budgets. Stuck detection: the same call 3× in a row, or the guard's no-progress signal, gives a warning, then a stop.
- Reasoning (`reasoning_content`, `<think>`) is logged and never sent back.
- JSONL run log in `.soro/runs/`.

### 2.3 Measured results
| what | result |
|---|---|
| Shortlist recall@16 on SoroBench v0 | BM25 86.7%, MiniLM 96.7% |
| Top-1 tool choice | Kev-0.8B rerank **87.8%** vs MiniLM 64.4% (McNemar p≈2e-5); confusers 18/20 vs 11/20 |
| Abstention (no tool fits) | Kev 5/10 (needs work) |
| Safety policy simulation | **0 wrong mutations, 0 out-of-catalog executions** |
| Binary size | 11.2 MB full; 2.86 MB zero-ML (`--no-default-features`) |
| CPU limits found | Full-menu LLM prefill is compute-bound (~100 GFLOP/s laptop; Qwen3-0.6B ≈ 10 s at 768 tokens); cross-encoder rerank 459–823 ms. So the plan is shortlist-first, with distillation later. |

**Caveat:** SoroBench v0 requests were written by Claude with the schemas in view. Treat it as a regression suite, not a headline benchmark (v1 fixes this).

### 2.4 Test status (all passing at `ed67145`)
| suite | count | what it proves |
|---|---|---|
| `cargo test --workspace` | 23 | unit: config, hashing, lock, guard, WAL chain, gate, parsers |
| `tests/e2e/run_e2e.py` | 19 | proxy end to end with fake servers, on both builds |
| `tests/e2e/audit_parity.py` | 8 tool lists | Rust audit = Python `soro-audit` |
| `tests/e2e/route_engines.py` | 13 | all engines, timeout fallback, think-stripping |
| `tests/e2e/run_agent.py` | 15 | harness: declined write never reaches upstream; approved write is WAL'd; second-run duplicate blocked; plan-only; stuck; budget; tokens |
| `tests/real/real_servers.py` | 14 | real `@modelcontextprotocol` filesystem / memory / everything servers through soro, driven by the official MCP Python SDK |

### 2.5 Not done yet (honest list)
- **No real-model run of `soro run` yet.** All tests use a scripted model. This is blocked on Ollama or an API key.
- No `--resume`, verification, compaction, planner/executor or sub-agents.
- No Claude Code plugin or hooks; no config writers for other clients.
- stdio only: no HTTP transport; resources/prompts are not proxied.
- No CI, no releases, no installers. The code lives inside the research monorepo.
- The HF Space `app.py` doesn't actually run Soro-Kev. The card is fixed locally but not pushed, and the Space should be paused or replaced.

---

## 3. File map

```
veyra/rust/                         Cargo workspace (Apache-2.0, v0.3.0-dev)
├── Cargo.toml                      members + shared deps
├── README.md                       user-facing quick start
├── crates/
│   ├── soro-core/src/
│   │   ├── config.rs               soro.toml ([[server]], [guard], [proxy], [router], [run], [lock], [trace])
│   │   ├── tool.rs                 tool cards, canonical hashing, side-effect class
│   │   ├── lock.rs                 soro.lock pin / diff / accept
│   │   ├── guard.rs                duplicate / in-flight / no-progress / budget
│   │   ├── wal.rs                  hash-chained write-ahead log, verify, replay
│   │   ├── trace.rs                JSONL trace events
│   │   └── audit.rs                static annotation audit
│   ├── soro-mcp/src/
│   │   ├── upstream.rs             stdio MCP client per server
│   │   ├── proxy.rs                aggregating MCP server; ProxyState::call; Mode A/B
│   │   └── lib.rs                  namespaced() (server__tool, ≤64 chars + hash)
│   ├── soro-route/src/
│   │   ├── lib.rs                  BM25
│   │   ├── embed.rs                MiniLM via candle (feature `embed`), disk cache
│   │   ├── engine.rs               embed / llm / soro-http engines (feature `remote`), strip_thinking, parse_llm_choice
│   │   ├── gate.rs                 execute / ask / abstain decide()
│   │   └── router.rs               Router::route with engine fallback
│   │   examples/sorobench*.rs      benchmark drivers
│   ├── soro-run/src/
│   │   ├── lib.rs                  run_task loop, RunConfig, Approval, Outcome, RunReport
│   │   └── llm.rs                  OpenAI chat + tool calling, reasoning capture
│   └── soro-cli/src/main.rs        `soro` binary: proxy, tools, lock, audit, route, run, wal verify
├── tests/e2e/                      fake_server.py, replay_server.py, run_e2e.py, audit_parity.py, route_engines.py, run_agent.py
├── tests/real/real_servers.py      official servers + official SDK
├── tests/fixtures/tool_lists/      8 real-world tools/list captures
└── bench/sorobench_tools/          catalog.json, requests.jsonl, shortlist/rerank/abstain/policy scripts + results
veyra/docs/                         SORO_RUNTIME_PLAN, WEEK1-3 reports, SORO_RUN_HARNESS, SORO_ROADMAP, this file
veyra/experiments/runtime_r1/       CPU prefill benchmarks (why menu-first on CPU failed)
reports/runtime_r1/                 their JSON results
releases/soro-kev-space/            HF Space (README corrected; app.py still needs replacing)
```

---

## 4. How to build, test and use

```
cd veyra/rust
cargo build --release                         # full: MiniLM, HTTP engines, soro run
cargo build --release --no-default-features   # zero-ML 2.86 MB: proxy, lock, guard, WAL, audit
cargo test --workspace
python tests/e2e/run_e2e.py   <abs path to target/release/soro(.exe)>
python tests/e2e/route_engines.py <soro>
python tests/e2e/run_agent.py <soro>
python tests/real/real_servers.py <soro>      # needs node/npx and the MCP Python SDK
```

Minimal `soro.toml`:
```toml
[[server]]
name = "fs"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]

[run.model]                      # only for soro run
base_url = "http://localhost:11434/v1"
model = "qwen3:8b"
```

Daily commands:
```
soro tools                       # every tool, side-effect class, lock state
soro lock / soro lock --diff     # pin, review changes
soro audit                       # annotation problems
soro route "show the last 10 commits"
soro run "tidy the notes folder" --plan-only
soro run "refund order o1" --yes-for shop__refund
soro proxy                       # MCP on stdio; point your client here
soro wal verify
```

Claude Code today (before the plugin exists), `.mcp.json`:
```json
{ "mcpServers": { "soro": { "command": "soro", "args": ["-c", "/abs/path/soro.toml", "proxy"] } } }
```

---

## 5. The plan

### 5.1 Principles
1. **Safety is deterministic; models only suggest.** No model output can turn a write into an auto-run. The gate, guard and lock are plain code.
2. **One core, many front-ends.** The proxy, hooks, harness and HTTP API all call the same `soro-core` policy, so a rule written once applies everywhere.
3. **Small and dependency-light by default.** The zero-ML build stays under 5 MB. ML is opt-in through features and `soro models pull`.
4. **Honest numbers.** Every claim has a script in `bench/` and a reproducible result file.

### 5.2 Track A: integrations
| id | what | done when |
|---|---|---|
| A1 | **Claude Code plugin**: registers `soro proxy`; `PreToolUse` hook (`soro hook claude-code`) gates built-in Bash/Edit/Write/WebFetch as well as MCP tools; `PostToolUse` writes to the WAL; `/soro-status`, `/soro-lock-review`; `soro init/restore/doctor claude-code`. *Verify the plugin and hook schemas against current docs first.* | one-command install; rug-pull blocked; repeated destructive Bash stopped; `soro restore` gives back the config byte-for-byte |
| A2 | Generic `soro hook <harness>`: payload → `ActionEvent {tool,args,cwd,session}` → shared policy → allow/deny/ask | adding a harness = one adapter file + tests |
| A3 | Config writers: Cursor, VS Code, Windsurf, Zed, Continue, Cline, opencode (+plugin), Codex CLI, Gemini CLI, Goose, Claude Desktop | CI compatibility matrix: config generated + parsed; headless smoke where possible |
| A4 | `soro serve --http` (Streamable HTTP, auth, per-session guard); `POST /route`, `POST /gate`; later PyO3/napi bindings | LangGraph / OpenAI Agents SDK examples run against it |
| A5 | Distribution: GitHub Releases (win/mac/linux × x64/arm64), shell + PowerShell installers, Homebrew, `cargo install`, `npx soro`, signed + checksummed; `soro models pull minilm` | fresh machine to working proxy in under 2 minutes |

### 5.3 Track B: harness (`soro run`)
| stage | contents | done when |
|---|---|---|
| R0 finish | Real-model runs: Ollama Qwen3-8B and one API model | 10 multi-step tasks on the 3 real servers, 0 unconfirmed writes, tool-call compliance and latency reported |
| R1 reliability | Hash-chained run log (reusing the WAL code); `--resume <id>`; `[run.verify]` read-back after writes; summarising compaction; retry/backoff | kill -9 mid-run → resume → no duplicate write |
| R2 orchestration | `[run.models.planner/executor/summarizer]`; sub-agents as bounded child loops; Kev per-step routing; parallel read-only calls | planner + small executor beats the small model alone |
| R3 interfaces | `soro run --serve` (OpenAI-compatible `/v1/chat/completions` with tools + gate); ratatui TUI with live approve/deny; `soro run --mcp` → `soro_delegate(task)`, so Claude Code can hand sub-tasks to a local model under soro's gate | Claude Code delegates a sub-task to a local model, and the write is approved |
| R4 evaluation | SoroBench-Agent: 50 multi-step tasks written blind to the schemas; success, steps, tokens, wrong/unconfirmed writes, wall time; all-tools vs shortlist; small model vs + Kev | publishable table |

**Harness design rules**
- Use the model's own reasoning; don't add "think step by step" prompting.
- The harness adds value through bounds, verification, safe pauses and per-step tool selection.
- Reflect and self-check steps are optional and must be shown to help before becoming defaults.

### 5.4 Track C: Rust core
1. **Policy engine:** a declarative `[policy]` with per-tool/server allow/ask/deny, path and argument patterns, rate limits and time windows. `soro policy test` replays recorded traces against it.
2. **Trust (v0.5):**
   - `is_mutation` classifier for unannotated tools (Kev head first, then distilled);
   - lookalike/shadowing detection across servers;
   - description-injection scanner on lock updates.
3. **Transport:** Streamable HTTP; upstream restart/backoff; proxy resources/prompts; an opt-in `list_changed` relay.
4. **Performance:**
   - MiniLM indexing (10 s today): candle `mkl`/`accelerate`, batching, threads;
   - proxy overhead target < 1 ms per call without routing; a criterion bench in CI.
5. **Observability:** OpenTelemetry export; `soro report` (calls, blocks, tokens saved per session).
6. **Quality:**
   - cargo-fuzz on JSON-RPC parsing and `parse_llm_choice`;
   - proptest for guard and lock;
   - clippy `-D warnings`, rustfmt, `cargo deny` (licenses/advisories), MSRV pinned;
   - CI on 3 OSes running the unit and e2e suites.

### 5.5 Track D: model (Soro-Kev R2)
- Distil Kev-0.8B/4B into a late-interaction (ColBERT-style) student with relevance, `is_mutation` and `missing_required` heads, plus more hard no-tool examples.
- **Goal:** Kev-level top-1 (≈88%, 18/20 confusers) at MiniLM-level CPU latency, with abstention well above 5/10.
- Trained on Kaggle/Colab GPUs.
- Shipped as an optional engine through `soro models pull kev-r2`.

### 5.6 Track E: credibility
- HF Space: pause it now; replace it with a real demo (Rust MiniLM + gate, or Kev on ZeroGPU).
- SoroBench v1: requests written by people who have not seen the schemas. Publish v0 only as a regression suite.
- Write-up: deterministic gating gives 0 wrong mutations; Kev reranking vs embeddings. Write it after v1 and real-LLM replication.

### 5.7 Schedule
| week | integrations | harness | core / model / credibility |
|---|---|---|---|
| 4 | Claude Code plugin + `soro hook` | R0 real-model runs | Space paused; repo extraction (§6.1) |
| 5 | config writers + compatibility matrix | R1 resume, verify, chained log | `[policy]`; CI on 3 OSes |
| 6 | installers + release pipeline → **v0.9 preview** | R1 compaction | trust: shadowing + injection scan |
| 7 | `soro serve --http`, `/route`, `/gate` | R2 planner/executor, sub-agents | Kev-R2 spec + training run |
| 8 | framework examples, docs site | R3 `soro_delegate`, `--serve` | SoroBench v1 collection |
| 9 | **v1.0 launch** | R4 SoroBench-Agent | write-up |

---

## 6. Making it a strong open-source project

### 6.1 Get it out of the research monorepo (week 4, before anything public)
1. Create a dedicated repo (e.g. `soro`) with this layout:
   - `crates/`, `tests/`, `bench/`, `docs/`, `examples/`, `integrations/claude-code-plugin/`;
   - the same Apache-2.0 license as today.
2. Carry history over with `git subtree split --prefix=veyra/rust` (or `git filter-repo --subdirectory-filter veyra/rust`). Copy in only the Soro docs.
3. **Scan for secrets before the first push:** run gitleaks or trufflehog over the *whole extracted history*. Test configs must reference env-var names only. Anything that looks like a token gets rotated anyway.
4. Leave research material (papers, conformal work, Kaggle logs, data) out of the product repo.
5. Check that the name is free on crates.io, npm, Homebrew and GitHub before announcing. If `soro` is taken, use `soro-mcp` / `sorod` for the packages and keep `soro` as the binary name.

### 6.2 Repository essentials
| file | contents |
|---|---|
| `README.md` | one-line pitch, 30-second GIF (rug-pull blocked, duplicate write blocked), install, 3-line config, Claude Code/Cursor snippets, honest benchmark table, "what it is not" |
| `LICENSE` | Apache-2.0 (patent grant, enterprise-friendly). Add `NOTICE` for model and attribution notes |
| `CONTRIBUTING.md` | build/test commands, how to add an engine / harness adapter / config writer, commit style, DCO sign-off |
| `CODE_OF_CONDUCT.md` | Contributor Covenant |
| `SECURITY.md` | private disclosure (GitHub Security Advisories), response times, scope: a gate/lock/guard bypass is a security bug |
| `GOVERNANCE.md` | maintainers, decision process (RFCs in `docs/rfcs/` for config/protocol changes) |
| `CHANGELOG.md` | Keep a Changelog + semver; `soro.toml` and `soro.lock` formats carry versions and migration notes |
| `.github/` | issue templates (bug, harness integration request, false block/allow), PR template, CODEOWNERS, dependabot, CI + release workflows |
| `examples/` | Claude Code, Cursor, opencode, Codex, LangGraph, OpenAI Agents SDK, Ollama `soro run` |
| `docs/` (mdBook or Starlight site) | concepts (lock, guard, WAL, gate), config reference generated from the structs, threat model, FAQ, benchmarks |

### 6.3 Engineering hygiene
- **CI on every PR:**
  - fmt, clippy, unit tests;
  - e2e with the fake servers;
  - both feature builds;
  - `cargo deny`;
  - binary-size check (zero-ML < 5 MB);
  - fuzz smoke.
- **Nightly:** real-server suite, full fuzz, benchmark regression.
- **Releases:** tag, then `cargo-dist` (or a custom matrix) builds the binaries, checksums, signatures (Sigstore/cosign or minisign), SBOM, Homebrew tap and npm wrapper.
- **Stability promise:**
  - `soro.toml`, `soro.lock` and the WAL formats are versioned; breaking changes only in minor versions before 1.0 and major versions after;
  - the hook payload/decision protocol gets a published JSON schema.
- **Threat model doc:** what soro protects against (rug-pulls, duplicate or runaway writes, unannotated writes, tampered logs) and what it does not (a malicious server's read results, a compromised host, prompt injection inside read data beyond the scanner).

### 6.4 Contributor on-ramps
- **Low effort:**
  - Harness adapters (`soro hook <name>`) and config writers are each one file plus a test. Label them `good first issue`.
  - Tool-list fixtures: anyone can contribute a real server's `tools/list` capture to `tests/fixtures`, and the audit runs on it.
- **Larger:** routing engines behind a small trait (`Engine::choose`), so community engines are easy to add.
- **Benchmarks:** SoroBench requests and tasks are welcome. Reviewers check that authors haven't seen the schemas.

### 6.5 Launch plan
1. **v0.9 preview (week 6):** a small group of MCP-heavy users; collect false blocks and allows.
2. **v1.0 (week 9):**
   - blog post "A firewall for agent tool calls" with the demo GIF and honest numbers;
   - Show HN; r/LocalLLaMA (harness + Ollama angle); MCP community channels;
   - listings in MCP server directories and awesome-mcp lists;
   - Claude Code plugin marketplace listing.
3. Afterwards: monthly releases, a public roadmap (GitHub Projects), and an RFC process for policy-language changes.

**Success signals:**
- installs (release downloads, Homebrew, npm);
- weekly active proxies, only via an opt-in telemetry flag (off by default and documented);
- external contributors;
- issues reporting a real blocked incident.

### 6.6 Model and data openness
- Soro-Kev weights stay on HF with an accurate model card: train data, known limits (abstention 5/10), and the eval scripts.
- SoroBench catalog, requests and scripts are open; results JSONs live in the repo.
- Nothing personal or credential-like goes in fixtures. Each fixture is checked before it is committed.

---

## 7. Extending it (developer guide)

- **Add a routing engine:** implement the engine in `soro-route/src/engine.rs` behind a feature; return a scored choice or abstain; add it to `router_config`; add a case to `tests/e2e/route_engines.py`. The gate stays untouched; engines never decide execution.
- **Add a harness integration (once A2 exists):** add an adapter in the hook module that maps the harness's payload to `ActionEvent` and the decision back; add a fixture payload and a golden-decision test; add a config writer plus a `soro restore` test.
- **Add a policy rule:** put it in `soro-core` so the proxy, hooks and `run` all get it. Add a unit test and a recorded-trace case for `soro policy test`.
- **Change a file format** (`soro.toml`, `soro.lock`, WAL): bump its version field, write a migration, note it in CHANGELOG, and open an RFC if it is user-visible.

---

## 8. Decisions and blockers (need the user)
| item | options | recommendation |
|---|---|---|
| Week-4 lead | Claude Code plugin + hooks / broad client coverage | **Claude Code first**: highest value, and it proves the hook layer |
| Real model for R0 | install Ollama + a model locally / an API key (env var only) | either; Ollama also tests the local-model story |
| HF Space | pause / replace with a real demo | pause now, replace in week 8 |
| Repo extraction + name | new repo name; check registries | do it in week 4, before any public link |
| Claude Code approval | approve the soro MCP entry when prompted | needed for the A1 tests |

## 9. Risks
| risk | mitigation |
|---|---|
| Hook/plugin APIs change across harnesses | adapters isolated + golden tests per harness version; verify docs each release |
| False blocks annoy users | `warn` modes, clear reasons in the deny message, `soro lock --accept`, a per-tool policy escape hatch |
| Small local models are poor at tool calling | per-step shortlists, Kev routing, plan-only mode; measured in R4 |
| CPU latency of ML routing | MiniLM default with cache; Kev-R2 distillation; zero-ML build always available |
| "Yet another agent framework" perception | lead with the gateway + hooks; `soro run` positioned as the safe local-model runner |
| Benchmark credibility | v1 written blind; scripts + raw results public; caveats in the README |
