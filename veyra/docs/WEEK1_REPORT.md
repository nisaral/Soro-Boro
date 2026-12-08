# Soro runtime: week 1 report (2026-12-05)

Plan: `veyra/docs/SORO_RUNTIME_PLAN.md` §9.

## Done

### 1. Rust workspace + `soro proxy` (v0.3 core): `veyra/rust/`
- 4 crates: `soro-core`, `soro-mcp`, `soro-route`, `soro-cli`. Release binary is **2.4 MB**, with no model and no Python.
- **MCP over stdio is hand-rolled rather than built on `rmcp`.** The proxy needs only initialize / tools/list / tools/call / ping. Passing JSON through untouched avoids dropping fields that typed SDK structs don't know. `rmcp` returns with Streamable HTTP.
- **Mode A (static session profile):**
  - Tools are namespaced `server__tool`.
  - `listChanged: false` is advertised; the list is never reordered or shrunk mid-session.
- **Guard** (ported from `soro_boro`):
  - Duplicate-mutation block returns the earlier result to the agent.
  - In-flight dedupe for concurrent retries.
  - Consecutive identical reads trigger a "no progress" stop.
  - Per-session call budget.
  - A failed mutation stays retryable.
  - Tools with no hints count as mutations.
- **Hash-chained WAL:**
  - Intent and outcome records for every mutating call.
  - `soro wal verify` detects tampering.
  - **Replayed on restart**, so a duplicate refund is blocked across a proxy restart.
  - Orphaned intents (crash mid-call) are reported.
- **`soro.lock`:**
  - Pins name + description + canonical input schema per tool.
  - A changed tool is hidden from `tools/list`, calls to it are blocked, and stderr plus `soro lock --diff` show the description and schema diff.
  - `on_change` / `on_new` can each be set to block or warn.
- **Tests:**
  - 15 unit tests (config, hashing, lock, guard, WAL, audit, BM25).
  - 12/12 end-to-end checks against a fake MCP server (`tests/e2e/run_e2e.py`): namespacing, first refund runs, **duplicate refund blocked after restart via the WAL**, other args allowed, WAL verifies, lock written, **rug-pulled tool hidden and blocked**, diff shown, `soro tools` output.

### 2. `soro audit` (static port)
- Exact parity with Python `soro_audit --dry-run` on all 3 saved tool lists (everything: 13 tools, filesystem: 14, memory: 9). The fields compared were `total_tools`, `missing_hint_count`, and per-tool `declared_hints` and `has_explicit_hints` (`tests/e2e/audit_parity.py`).
- Two checks Python lacks:
  - `hint_conflict`: a mutating name with `readOnlyHint: true`.
  - `destructive_unflagged`: a destructive description with no `destructiveHint`.
- Caveat: these 3 official servers annotate every tool, so parity on the missing-hints path is shown only by unit test. Run it against unannotated community servers next.
- The dynamic two-call sandbox verification remains in Python.

### 3. Honesty gaps
- **Found a bigger gap than planned: the HF Space does not run Soro-Kev at all.**
  - `releases/soro-kev-space/app.py` imports only gradio.
  - It routes with hashed bag-of-words plus token boosts and a fixed temperature of 0.20.
  - It builds a cumulative-mass set it labels "Mondrian LAC Conformal".
  - Its card claimed "the neural pointer scorer". The card is fixed locally.
- **The card's q_hat claim was also wrong.** `SoroHarness.route()` *does* apply `q_hat` by default (`pipeline.py:611-621`, `conformal_gate` at `:721`). The corrected card says so and explains why coverage is still not end to end: for menus over 16 tools, the lexical shortlist runs first.
- The human split being identical to the held-out split, and the 115-base-query limit, were **already disclosed** in both model cards (README lines ~160 and ~275).
- **Not pushed to Hugging Face.** Publishing needs your OK. The better fix is to make the Space actually load `soro-kev-0.8b` (ZeroGPU), or retitle it "routing UI mock".

## R1 gate (model runtime): FAILED on CPU. The fix is architectural, not a runtime swap

Data:
- `reports/runtime_r1/r1_0.8b.json` (Soro-Kev-0.8B with its real pointer head, 16-tool menus).
- `r1_backbone_probe.json` (base backbones, prefill only).
- `r1_hw_sanity.json` (matmul throughput).

Machine: Windows laptop, 20 logical CPUs, RTX 4050 Laptop. torch 2.6, transformers 5.22, **no `fla` kernels installed**.

| prefill | ~770 tok (16 tools) | ~1500 tok (32) | ~3000 tok (64) |
|---|---|---|---|
| Soro-Kev-0.8B, CPU fp32 (p50 / p95, real menus) | 62.2 s / 105.9 s | stopped | stopped |
| Qwen3.5-0.8B base (DeltaNet hybrid), CPU fp32 | 34.6–39.2 s | – | – |
| Qwen3-0.6B base (attention only), CPU fp32 | 10.0–10.6 s | 28.6–35.4 s | – |
| Qwen3.5-0.8B base, CUDA fp16 | 0.66–0.71 s | 0.80–1.26 s | 4.2–6.0 s |
| Qwen3-0.6B base, CUDA fp16 | 0.24–0.35 s | 0.82–0.84 s | 2.6 s |

The gate is 32-tool CPU p95 ≤ 500 ms. It **fails by 50–200×**. The three causes, in order of how much they matter:

1. **Arithmetic, independent of the runtime.**
   - A full-menu prefill costs about 2 × params × tokens: 32 tools ≈ 1,500 tokens ≈ 1.8 TFLOP for a 0.6B model.
   - This CPU measures about 100 GFLOP/s fp32 (fp32 matmul at 1/4/8/14 threads: 23/69/110/96 GFLOP/s), so 10 s for 768 tokens is exactly compute-bound.
   - A desktop CPU with int8 might deliver 1–2 TOPS effective, which is still about 1–2 s.
   - No choice among ort, candle or llama.cpp changes this. So the ONNX export and runtime comparison is **moot for the CPU path** and was not run.
2. **The DeltaNet fallback.** Without `fla`, Qwen3.5-0.8B is about 3.5× slower than Qwen3-0.6B on CPU and about 2–3× slower on GPU, beyond the parameter ratio.
3. **This laptop**, at roughly 100 GFLOP/s CPU, makes the absolute numbers about 5–10× worse than a typical dev desktop. Even so, (1) fails on any CPU.

**Decision (plan §6 fallback, sharpened):**
- **v0.4 CPU path: no full-menu LLM prefill per request.** A shortlist using BM25 plus a small bi-encoder, with tool embeddings computed once per session, so each request embeds only the query (milliseconds).
- **Kev rerank is opt-in on GPU** (16 tools ≈ 0.25–0.7 s on a laptop GPU) until Kev-R2.
- **Kev-R2 (new, highest-leverage model change): put the menu before the query.**
  - Today's prompt is `State → Question → Options`, so the static session menu has to be re-encoded on every request.
  - With options first, the menu's KV cache (or the fixed-size DeltaNet state) is computed **once per session**. Each request then prefills only about 30–60 query tokens: ~60 GFLOP, about 0.6 s on this laptop, tens of ms on a normal CPU, a few ms on GPU.
  - Cost: option tokens no longer attend to the query. The pointer query vector still attends to every option, so this becomes late interaction. **It needs retraining and must be checked against the current accuracy.**
  - This is a research and training task, not runtime work.

## Fixes after review (same day)
- **Guard replays are labelled.**
  - Blocked duplicates start with `[soro-guard: duplicate mutation blocked; returning cached result from <UTC time> (Ns ago)]`, say the tool was NOT run again, and carry `_meta["soro/guard"] = {replay: true, original_at, ...}`.
  - The cached result follows under a "not a fresh execution" header.
- **No secrets in the WAL by default.**
  - Arguments were already never written (records carry only the hashed call key).
  - Results now follow `wal_results = "hash"` by default (SHA-256 plus length), or `"full"` / `"none"`.
  - After a restart under `hash`, the agent is told the earlier call succeeded but its result was not kept.
  - The e2e test checks that the WAL contains neither the result nor the arguments.
- **Tool names are always valid.**
  - Names match `^[A-Za-z0-9_-]{1,64}$`. Anything over 64 characters, or with replaced characters, gets a deterministic `_<6 hex digits>` hash suffix.
  - Calls map back through the stored (server, tool) pair, not by parsing the name.
  - Colliding names stop startup with a clear error.
- **`soro lock --accept <tool>` / `--accept-all`.**
  - Bare `soro lock` pins only new tools. Changed tools keep their old pin and stay blocked, and the command prints the exact `--accept` line to run after reviewing the diff.
- **Audit parity on 8 real tool lists (119 tools)**, including `duckduckgo` with 2 unannotated tools, so the missing-hints path is tested on real data.
  - The Rust-only check flags 7 tools in cyanheads `git-mcp-server` whose descriptions are destructive but which declare no `destructiveHint`.
- Tests: 18 unit tests; 19/19 e2e checks (fake server); 9/9 checks against **3 real MCP servers** (filesystem, memory, everything) driven by the **official MCP Python SDK client**.
- Claude Code sees the proxy (`claude mcp list` → "Pending approval"). Approving a project MCP server is the user's step, so the Claude Code connection is not verified end to end.

## Ecosystem notes (from the review, not independently verified here)
- Claude Code has built-in MCP tool search with deferred schemas and a discovery cache.
- Codex re-listing sits behind a default-off flag and does not invalidate its deferred `tool_search` catalog (openai/codex#33266, per the review).
- **Correction (week 3 review):** opencode's `dev` branch does re-list on `list_changed`. Do not cite it as broken unless a local version reproduces the bug.
- The reasons that stand: per the review, only about half of tracked clients (16/31) support `list_changed`; the 2026-07-28 spec makes clients opt in; and changing the tool list mid-session forfeits the prompt-cache discount on tool definitions (cached reads cost a fraction of list price).
- None of this was verified independently here.
- → Keep Mode A (fixed list per session) as the default. Drop Mode C (append-only `list_changed`) from v0.4.

## Not done / open
- Mode C is dropped based on the review's ecosystem notes (above). It was not tested here.
- SoroBench-Tools v0 was started in week 2 (see `WEEK2_REPORT.md`).
- The Hugging Face Space is still live with the bag-of-words `app.py`. Pausing it or replacing it is the user's call.
