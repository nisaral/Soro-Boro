# Soro Runtime: plan to turn the Python harness into a downloadable tool-routing runtime

Written 5 Dec 2026. Scope: the **product** (`veyra/`, `soro`, `soro_boro`, `soro-audit`, the Soro-Kev 0.8B/4B checkpoints on Hugging Face). The Omni and conformal research track is separate and is not covered here.

---

## 0. The pitch in one sentence

> **Soro is one local binary that sits between any agent (Claude Code, opencode, Hermes, Cursor, your own code) and all of your tools and MCP servers.** It picks the right tool with a small local model, fixes broken arguments, stops loops and double-writes, and shows exactly why each call ran or was blocked.

**Not:** another agent framework, another coding agent, or an LLM gateway.
**Is:** the tool layer every agent shares.

---

## 1. Corrections to the pitch you pasted

The direction is right. These parts would hurt credibility or the moat:

| Pitch says | Problem | Do instead |
|---|---|---|
| "$47k weekend loop", "$200–$4k incidents documented" | Unsourced. A launch post built on unverifiable horror stories gets dismissed on Hacker News. | Quote only incidents with a public link. Better: publish **our own** measurements (loops caught on τ-bench, SWE-agent or open agent traces). |
| Loop guard as the core feature | It's "a 20-line hash counter", as the pitch itself admits. Anyone can copy it in an afternoon. **Not a moat.** | Keep it as table stakes. The moat is routing (§3). |
| "Rewrite in Rust (preferred) or Go" | Rewriting everything first means months with nothing shipped. | Rust core, built **in slices** behind the existing Python API. Ship the binary at week 3, not month 4. |
| "Make it downloadable like Claude Code / opencode / Hermes" | Building another full coding agent puts you against Anthropic, OpenAI and SST. You lose. | Be the thing those tools **plug into**: an MCP proxy plus guard. Offer a tiny `soro chat` only as a demo. |
| "359 servers census, 40% omit readOnlyHint" | Good asset. Check it's reproducible before launch: `soro-audit` re-run, date-stamped, raw JSON published. | Make it a living public leaderboard (§7). |
| "MCP proxy with progressive discovery" as if it's open space | Agent clients and gateways are already adding tool search and filtering (client-side tool search, Docker MCP Gateway, agentgateway, Portkey/LiteLLM MCP gateways, mcp-use). **Verify the current state before claiming anything.** | Compete on **quality of selection plus safety per call**, measured publicly, not on having filtering at all. |

### Honesty gaps in the current code (fix before launch)
- **The HF Space card says `SoroHarness.route()` does not apply `q_hat`.** `pipeline.py` now has a `conformal_gate`, so check the card and the code agree, and fix whichever is wrong.
- **`val_external_human.jsonl` is byte-identical to `val_external_heldout.jsonl`.** The 85.67% / 90.58% figures rest on **115 unique base queries**. Fine for a model card; too thin for a product claim.
- **Argument repair is mostly hand rules** (`COMMON_SYNONYMS`, camelCase→snake_case). It works, but the model's `arg` head is barely used. That's free accuracy left on the table (§3.3).

---

## 2. Why this can win: the moat

A client (Claude Code, Cursor) sees **one session**. A gateway sees **many servers, many sessions, over time**. Soro's defensible pieces are the ones that need a model plus that cross-server view:

*(Revised 5 Dec after review: the wedge is the cross-server firewall plus mutation-aware guarding. Token savings are secondary, because prompt caching blunts them; see §3.4.)*

1. **Cross-server MCP firewall (the wedge).**
   - **`soro.lock`:** hash every tool's name, description and input schema at `soro init`. If a server later changes a tool silently (a rug-pull or injection), block the call and show the diff.
   - **Note:** pinning alone is table stakes. Invariant's mcp-scan already does tool pinning, so check its current scope. It becomes defensible when combined with the items below.
2. **Automatic safety classification for sloppy servers.**
   - About 40% of servers omit `readOnlyHint` (our census).
   - Soro-Kev's `is_mutation` and `missing_required` heads fill that gap locally, so the guard is strict on writes even when the server never said it writes. This is the clearest reason to have a model in the proxy path.
3. **A local tool-selection model.**
   - A cheap shortlist (BM25 + small embedding) narrows the catalog to 16–32 tools. Soro-Kev then reranks **only those** and returns execute / ask / abstain.
   - It never prefills hundreds of tools; on CPU that would take tens of seconds.
4. **Cross-server safety.** Spot **lookalike or shadowing tools** across servers (two servers offering `send_email`, a new server copying a trusted tool's description). Prefer the trusted origin. Only a layer that sees all servers can do this. Our own research found that softmax-style tool choice breaks under lookalikes while per-tool scoring plus provenance holds up. That finding becomes a product feature.
5. **Mutation-aware guard.** Loop detection, no-progress detection and idempotency driven by the model's `is_mutation` prediction plus MCP annotations. Strict on writes, relaxed on reads, so fewer false blocks than a dumb counter.
6. **Context savings (secondary, only if measured as effective cached cost).** See §3.4.
7. **A data flywheel (later).** v1.0 ships clean JSONL trace export only. `soro tune` (local LoRA refresh) waits until real traces exist and is kept out of the runtime binary.

---

## 3. Target architecture

```
 Claude Code / opencode / Hermes / Cursor / LangGraph / your code
          │  (MCP stdio or Streamable HTTP, or the Python/TS SDK)
          ▼
 ┌──────────────────────── soro (single Rust binary) ───────────────────────┐
 │ 1. INDEX   connect to N upstream MCP servers, OpenAPI specs and local     │
 │            functions; normalise to ToolCard; cache embeddings             │
 │ 2. ROUTE   shortlist (BM25 + embedding) → Soro-Kev rerank → decision      │
 │            EXECUTE / ASK / ABSTAIN, plus missing_required and is_mutation │
 │ 3. REPAIR  JSON-schema validate → coerce → model arg mapping → reject     │
 │ 4. GUARD   loop / no-progress / budget / idempotency claim / WAL          │
 │ 5. TRUST   server provenance, lookalike detection, annotation lint        │
 │ 6. TRACE   OpenTelemetry spans, `soro trace` TUI, JSONL export            │
 └──────────────────────────────────────────────────────────────────────────┘
          │
   upstream MCP servers · REST APIs · databases · shell (policy-gated)
```

### 3.1 How agents use it (three modes)
1. **Proxy mode (the main one).** Agent config lists **one** MCP server, `soro`, which fronts all the others. How it exposes tools is decided by the cache rules in §3.4, not by guesswork.
2. **Library mode.** `pip install soro` / `npm i @soro/sdk` wrap your own tools (today's `@soro_wrap` and `SoroHarness`, backed by the Rust core).
3. **Audit / CI mode.** `soro audit <server>` and a GitHub Action (exists today as `action.yml`).

### 3.2 Language choice
- **Core: Rust.** No Python needed at runtime, cheap concurrency (tokio), and the official Rust MCP SDK (`rmcp`). Embedded stores: `redb` or SQLite for claims and the WAL.
  - **Not a tiny static binary.** The guard, proxy and audit build as a small binary. The model runtime (`libonnxruntime`, 50–150 MB depending on execution providers) is fetched by `soro models pull`.
  - **The binary works without a model:** guard, lock and audit run, and routing falls back to the shortlist only.
- **Model runtime:** compare in week 1 on packaging and latency:
  - ONNX Runtime (`ort`);
  - `candle` (pure Rust, simplest packaging, if the backbone is supported);
  - llama.cpp/GGUF.
  - **Risk:** Soro-Kev-0.8B uses the Qwen3.5 hybrid backbone (Gated DeltaNet layers). Exporting those layers to ONNX or GGUF may not be supported yet. **Check in week 1** (task R1).
  - **Fallback:** ship the standard-attention Qwen3-0.6B or Qwen3-4B pointer checkpoint (exports cleanly), or distil into a small cross-encoder.
  - Merge LoRA into the base, export backbone plus pointer head as one graph, int8-quantise for CPU.
- **Bindings:** PyO3/maturin (Python), napi-rs (Node/TS).
- **Keep Python** for training, evaluation and `soro tune`. Never in the hot path.

### 3.3 Making the engine better (model roadmap)

| Version | Change | Why |
|---|---|---|
| Kev-R1 (weeks 1–6, **in v0.4**) | **Two-stage engine from the start.** BM25 + small embedding shortlist to 16–32 tools, then the pointer reranks only those (~2–3k tokens). Export to int8, apply `q_hat` everywhere. **CPU gate: 32-tool rerank p95 ≤ 500 ms.** If it misses, use a small cross-encoder on CPU and keep Kev for GPU machines. | A full-catalog prefill on CPU takes tens of seconds |
| Kev-R2 (month 2–3) | Per-tool scoring for safety (lookalikes), comparison only inside the shortlist; cached tool encodings (needs a catalog-before-query variant, since the shipped model reads the state first) | Robustness and latency |
| Kev-R2, **low priority** | Model-based arg repair, only if traces show rules plus clear errors aren't enough. Default: return a crisp schema-validation error with `missing_required` hints so the host LLM fixes it in one turn | Frontier models rarely fail mapping on small toolsets; they fail on missing context and bad IDs |
| Kev-R3 (month 3) | **Multi-tool head:** "which of these are needed, and how many times" (parallel calls), instead of exactly one | Real requests need several tools |
| Kev-R3 | Hard negatives from real cross-server collisions plus lookalikes; held-out-server evaluation | Robustness |
| Kev-R4 (ongoing) | `soro tune`: local LoRA refresh from the user's own traces; optional community dataset | Flywheel |

### 3.4 Proxy modes and the prompt-cache trap (added after review)

**The trap.** Tool schemas sit at the start of the prompt prefix in Claude Code, Cursor and the raw APIs, so prompt caching makes a big **static** tool block cheap: cache reads cost a fraction of normal input. If Soro changes `tools/list` mid-session, it busts the cache for the whole conversation after the tool block. That can make a session **more** expensive and slower. Clients also handle `notifications/tools/list_changed` unevenly; some read the list once.

**Modes (choose per client and catalog size, from measurements):**

| Mode | How | Cache | Cost |
|---|---|---|---|
| **A. Static session profile (default)** | Pick the toolset once at session or workspace start (shortlist from workspace, recent use and the user's first request), then freeze it | Preserved | May miss a tool later; agent can fall back to B |
| **B. Two-tool meta-proxy** | Expose only `soro_find_tools` + `soro_call`; use above ~50–100 tools | Preserved | Extra LLM round-trip per new tool; loses native schema-constrained decoding |
| **C. Append-only activation** | For clients that honour `list_changed`: only **append** discovered tools to the end, never remove or reorder | Mostly preserved (verify per client) | Client-dependent |

**Rule:** never reorder or remove tools mid-session. Guard, lock and trust apply identically in every mode.

**Measure, don't assume.** SoroBench-Tools reports **effective cached cost** (cache reads, cache writes and uncached tokens, priced) and wall-clock time per task for each mode against "all tools in context". Test with each client's real behaviour, captured in a compatibility matrix.

---

## 4. Rust workspace layout

**Revised:** start with **4 crates**. Split later only if compile times or ownership demand it:
- `soro-core` (types, config, guard, lock/trust, repair, audit);
- `soro-route` (shortlist + model runtime + gate);
- `soro-mcp` (stdio first; Streamable HTTP after stdio is solid);
- `soro-cli`.

The 10-crate tree below is the eventual target, not week 1.

```
soro/                       (new top-level repo or veyra/rust/)
├─ crates/
│  ├─ soro-core      ToolCard, Decision, Policy, errors, config (soro.toml)
│  ├─ soro-mcp       upstream clients and downstream server via rmcp; stdio + Streamable HTTP
│  ├─ soro-index     catalog normalisation (MCP, OpenAPI, Python sig, Agent Skills), embedding cache
│  ├─ soro-route     shortlist + ONNX Kev reranker + decision gate (port of conformal_gate)
│  ├─ soro-repair    jsonschema validation, coercion, key mapping (port of repair_arguments)
│  ├─ soro-guard     loop/no-progress detector, budgets, claim store, hash-chained WAL (port of soro_boro)
│  ├─ soro-trust     server provenance, lookalike/shadow detection, annotation lint
│  ├─ soro-audit     port of cli_audit.py and the standalone auditor
│  ├─ soro-trace     OpenTelemetry + JSONL + TUI viewer (ratatui)
│  └─ soro-cli       `soro` binary: proxy | audit | route | trace | doctor | models | chat
├─ bindings/python   PyO3: keeps `from soro import SoroHarness, soro_wrap` working
├─ bindings/node     napi-rs
└─ models/           download manifest (HF repo, sha256, ONNX files)
```

**Mapping from today's code (port, don't redesign):**

| Today (Python) | Becomes |
|---|---|
| `soro_boro/boundary.py`, `claim.py`, `wal.py`, `lifecycle.py`, `identity.py` | `soro-guard` |
| `soro/harness/pipeline.py` (`conformal_gate`, `repair_arguments`, `route`) | `soro-route` + `soro-repair` |
| `soro_boro/router.py`, `soro/routing/kev_local.py` | `soro-route` (ONNX) |
| `soro/adapters/mcp.py`, `stdio_mcp_client.py`, `openapi_importer.py` | `soro-mcp` + `soro-index` |
| `soro/cli_audit.py`, `standalone/soro-audit` | `soro-audit` |
| `soro_boro/server.py` (FastAPI `/v1/route`) | `soro proxy` (MCP) + optional HTTP `/v1/route` |
| `soro/observability`, `soro/boundary/trace.py` | `soro-trace` |

Leave behind: `soro/bench`, `soro/lab`, `soro/omni_data`, `soro/routing/eval_*`, research `upp.py`. They stay in the research repo.

---

## 5. User experience (what "downloadable" means)

```bash
# install (pick one)
curl -fsSL https://soro.dev/install.sh | sh        # or: brew install soro / cargo install soro / npm i -g @soro/cli
soro init                     # finds MCP servers in Claude Code / Cursor / opencode configs, writes soro.toml
soro models pull kev-0.8b     # downloads ONNX weights from HF, checks sha256, runs on CPU
soro proxy                    # one MCP endpoint that fronts all your servers
soro trace                    # live TUI: every call, route decision, repair, block, with reasons
soro audit "npx -y @modelcontextprotocol/server-filesystem /tmp"
```

- **`soro init` must write the agent's config for you.** For example, add `soro` as the only MCP server in Claude Code / opencode / Cursor. One command from install to working is what makes tools spread.
  - It must be **fully reversible**: a timestamped backup and `soro restore`.
  - **No silent rewrites:** it shows the diff and asks first.
  - `soro doctor` checks that the backup exists, that passthrough works for every upstream server, and that the client config schema still matches.
  - It must fail safe if a client update changes the config format.
- **`soro.toml` example:** upstream servers, trust level per server, guard thresholds, budget per session, policy for mutations (`ask` / `allow` / `block`).
- **Default policy is safe:** mutations on untrusted servers require ASK; loops beyond N identical calls are blocked with a clear message the agent can read.

---

## 6. Build order (ship every 2–3 weeks)

| Weeks | Ship | Done when |
|---|---|---|
| 1 | **R1 gate:** export candidates (attention-only 0.6B first, 0.8B DeltaNet second) to int8 in `ort` / `candle` / llama.cpp. CPU p50/p95 at **16, 32, 64 tools**. Runtime library size and linking on Windows, macOS and Linux. Parity with PyTorch within 1e-3 on 200 rows | If 32-tool CPU p95 > 500 ms → small cross-encoder on CPU, Kev on GPU |
| 1–3 | **v0.3 `soro` binary:** stdio passthrough proxy + guard (loop, no-progress, idempotency) + **`soro.lock`** hash pinning + ported `audit` + JSONL trace + §1 honesty fixes | Works in front of Claude Code and opencode with 3 real MCP servers; a tool-description change is blocked with a diff |
| 4–6 | **v0.4 routing:** shortlist + rerank, execute/ask/abstain, proxy modes A/B/C (§3.4) with a client compatibility matrix, schema-validation errors with `missing_required` hints | SoroBench-Tools shows accuracy **and effective cached cost** per mode vs all-tools-in-context |
| 7–9 | **v0.5 trust:** `is_mutation`-driven safety classification for servers missing hints, lookalike/shadow detection, provenance policy | Catches seeded shadowing and rug-pulls; false-block rate reported |
| 10–12 | **v1.0:** install script + 2 package channels (brew/curl and cargo or npm), reversible `soro init` + `soro restore` + `soro doctor` for 2–3 clients, docs, monthly census | First-run to working in under 2 minutes on a clean machine |
| **after v1.0** | PyO3/napi bindings, `soro tune`, ratatui TUI, Streamable HTTP, model arg repair | Only once the proxy has users; the Python harness talks to `soro` over local stdio/HTTP meanwhile |
| ongoing | Kev-R2…R4 (§3.3) | Each release beats the last on the public benchmark |

---

## 7. Proof: benchmarks and numbers to publish

Build **SoroBench-Tools**, an open, reproducible benchmark people can run against any router:
- **Selection accuracy at scale:** real MCP servers combined into catalogs of 20 / 100 / 500 tools; hand-written requests (not model-generated, **unlike today's val set**); held-out servers.
- **Context cost:** tokens sent per task, with all tools in context vs Soro proxy, using the same agent model.
- **Safety:**
  - loops stopped and duplicate mutations prevented on replayed real traces;
  - false-block rate (blocking a legitimate repeat) — must be reported;
  - lookalike/shadow detection rate.
- **Latency:** p50/p95 on a laptop CPU and a 4050 GPU, per catalog size.
- **Baselines:** all tools in context; client-side tool search where available; embedding top-k; a gateway's filter; Soro.
- **Living census:** re-run `soro audit` on the public MCP registry monthly and publish the leaderboard.

---

## 8. Risks

| Risk | Mitigation |
|---|---|
| DeltaNet layers won't export | Ship the attention-only checkpoint; distil later |
| Clients add good built-in tool search | Win on cross-server trust, guard and accuracy numbers; integrate as their backend instead of competing |
| Scope creep into "agent framework" | Rule: Soro never calls an LLM itself, except the optional `soro chat` demo |
| False blocks annoy users | Default to `warn` for reads, `block` only for repeated mutations; every block explains itself and has an override |
| MCP spec churn | Use `rmcp`, follow spec releases, test against reference servers in CI |
| One-person bandwidth | Ship the guard plus audit binary first (already built in Python); routing second. Bindings, tune, TUI and HTTP are deferred past v1.0 |
| **Prompt-cache invalidation makes Soro cost more** | Static profiles by default, append-only changes, meta-proxy for large catalogs; measure effective cached cost (§3.4) |
| **CPU prefill too slow** | Shortlist to 16–32 tools from v0.4; 500 ms gate; CPU cross-encoder fallback |
| **Model runtime packaging** | Runtime downloaded on `soro models pull`; binary works without it (shortlist-only routing) |
| **`soro init` breaks a client config** | Diff and confirm, backup, `soro restore`, `soro doctor` schema check |

---

## 9. First tasks for the coding agent (week 1)

In order of risk retired (revised after review):

1. **R1 gate:** the week-1 row of §6 (export, latency at 16/32/64 tools, runtime packaging on 3 OSes, parity on 200 rows). Report which checkpoint and runtime ship, and whether the CPU cross-encoder fallback is needed.
2. **Thin Rust proxy:** 4-crate workspace; `soro proxy` over **stdio only** using `rmcp`; guard ported from `soro_boro` (claim store and WAL, same tests); `soro.lock` hash pinning with a diff on change.
3. **Port `soro-audit`** (diff against the Python output on the 3 raw tool lists in `standalone/soro-audit/`) and fix the §1 honesty gaps. That gives a shippable v0.3.
4. **Client cache-behaviour check:** for Claude Code and opencode, record whether they honour `list_changed` and what a tool-list change does to cached tokens. This decides the default proxy mode.
5. **Only then** write SoroBench-Tools: 100 hand-written requests over 5 real servers, measuring accuracy plus effective cached cost per mode.
