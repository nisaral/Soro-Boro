# Soro runtime: week 2 report (2026-12-05)

Plan: `SORO_RUNTIME_PLAN.md` §6. This covers the v0.3 definition of done and the start of v0.4. Week 1: `WEEK1_REPORT.md` (commit `d1244f1`).

## 1. v0.3 in front of real servers and a real client: done, except one approval step
`tests/real/real_servers.py` runs soro in front of **3 real MCP servers**: `@modelcontextprotocol/server-filesystem`, `server-memory` and `server-everything`, from the local npx cache, so nothing was downloaded. It drives them with the **official MCP Python SDK client**, which validates every message strictly. Result: 14/14 checks pass.
- 36 tools from 3 servers; all names are 64 characters or fewer.
- Real file read works through the proxy.
- A duplicate `memory__create_entities` is blocked.
- An unknown tool returns a JSON-RPC error and the session survives.
- Mode B passes too (section 4).

**Claude Code:** with a project `.mcp.json`, `claude mcp list` finds the proxy and shows "⏸ Pending approval". Approving a project MCP server is the user's step, so an end-to-end Claude Code session is not yet verified. opencode is not installed on this machine.

## 2. SoroBench-Tools v0: `veyra/rust/bench/sorobench_tools/`
- **Catalog:** 5 real servers, 102 tools, from captured `tools/list` output.
  - filesystem (14), memory (9), cyanheads git (28), chrome-devtools (30), datadog (21).
  - Full catalog in context costs about 19k tokens; a 16-tool shortlist about 3k.
- **Requests:** 100 total.
  - 70 direct.
  - 20 cross-server confusers (git log vs Datadog logs vs browser console; browser trace vs RUM performance; fs read vs `git show`; …).
  - 10 out-of-catalog, gold = abstain.
  - Mutation flags and multi-gold labels where two tools are both right.
- **Caveat:** Claude wrote the requests while looking at the tool lists, not real users. Treat this as a smoke benchmark. Before publishing, replace or extend it with requests from people who have not seen the tool descriptions.

### Shortlist ceiling (90 tool rows)
| stage | R@1 | R@5 | R@16 | R@32 |
|---|---|---|---|---|
| BM25 (Rust, `soro-route`) | 55.6% | 77.8% | 86.7% | 92.2% |
| all-MiniLM-L6-v2 (22M), CPU 36 ms/query on this laptop | 64.4% | 87.8% | **96.7%** | 97.8% |
| RRF(BM25, MiniLM) | **71.1%** | **90.0%** | 94.4% | 96.7% |

**BM25 alone caps any reranker at 87%.** Its misses are paraphrases ("remember that…" vs "knowledge graph entities"). → The v0.4 shortlist is MiniLM top-16 (fused with BM25 only for ordering).

### Soro-Kev-0.8B as reranker (MiniLM top-16 + `__abstain__`, RTX 4050, fp32)
| | top-1 on 90 tool rows | confusers (20) | abstain correct (10) |
|---|---|---|---|
| MiniLM top-1 | 58/90 = 64.4% | 11/20 | n/a |
| **Soro-Kev-0.8B** | **79/90 = 87.8%** (95% CI 79.4–93.0%) | **18/20** | 5/10 |

- Paired comparison: 23 rows only Kev gets right vs 2 only MiniLM gets right. Exact McNemar **p ≈ 2e-5**.
- The gold tool was in the shortlist for 87/90 rows, so Kev picks correctly in **79/87 = 91% of reachable cases**.
- **The engine is worth having.** This is the first evidence on a catalog Kev was not trained on.

Problems this exposed:
- **Abstention is weak at 0.8B (5/10).** This matches the model card's 17/33 on BFCL irrelevance.
- **Overconfident errors.**
  - d001, c006 and c018 are wrong at p ≥ 0.93.
  - d020 ("dump everything stored") went to **`memory__delete_entities`** at p = 0.68.
  - So the router's confidence must never bypass the mutation guard. Calibration on unseen catalogs is a Kev-R2 item.
- **Latency:** 645 ms p50 / 2.7 s p95 on a laptop GPU, because the DeltaNet and causal-conv kernels run their slow fallbacks. CPU is ruled out (R1, `WEEK1_REPORT.md`).

## 3. R1 consequences (detail in `WEEK1_REPORT.md`)
CPU prefill of a full menu is compute-bound and misses the gate on any CPU. The structural fix is **Kev-R2 "menu first"**: compute the static session menu once (KV cache or DeltaNet state), then prefill only about 30–60 query tokens per request. That needs retraining.

## 4. Mode B (`[proxy] mode = "find"`): done
- `tools/list` returns exactly two fixed tools:
  - `soro_find_tools(query, limit)`, which returns names, schemas and side-effect class;
  - `soro_call(name, arguments)`.
- The list never changes, so the prompt cache is safe for any catalog size.
- `soro_call` goes through the same lock, guard, WAL and trace path.
- An unknown inner tool gets an in-band hint to search again.
- Search is BM25 for now (R@5 77.8%). It moves to MiniLM (R@5 87.8%) when the Rust embedder lands.
- Mode C (append-only `list_changed`) is dropped (ecosystem notes in `WEEK1_REPORT.md`).

## Tests now
- 18 unit tests.
- 19/19 e2e checks (fake server).
- 14/14 real-server checks (official SDK).
- Audit parity on 8 real tool lists.

## Week 3 plan
1. **Rust embedder for the shortlist and Mode B.** Run MiniLM in-process (candle or ort), with tool embeddings computed once per session. It needs new crates, plus a model download on the user's machine via `soro models pull`.
2. **`soro route` / execute-ask-abstain:**
   - MiniLM shortlist → optional Kev rerank (GPU, `--engine kev`).
   - The q_hat set decides execute, ask or abstain.
   - Mutations always pass through the guard.
3. **SoroBench cached-cost harness:** effective input tokens per mode (A all tools, A plus client tool search, B find/call) using the published cache-read discounts.
4. **Kev-R2 experiment spec (Kaggle/GPU):**
   - Menu-first prompt with late interaction, plus more hard no-tool rows.
   - Measure accuracy, abstention and calibration on SoroBench v0 against the current 87.8% / 5/10.
5. **User actions pending:**
   - Approve the soro server in Claude Code once to finish the client check.
   - Decide on the HF Space (pause it, or replace `app.py` with the real model).
