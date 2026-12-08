# Soro runtime: week 3 report (2026-12-05)

Builds on `WEEK2_REPORT.md` (commit `60e21ff`). Inputs: the week-3 review, and "we can have a plug-in of any LLM model too".

## 1. Routing is now a pipeline with pluggable engines
```
request -> shortlist (MiniLM top-k, BM25 fallback) -> engine -> gate -> EXECUTE | ASK | ABSTAIN
```
Engines are set in `[router]` or with `soro route --engine`:

| engine | what | needs |
|---|---|---|
| `embed` (default) | MiniLM cosine only | nothing extra |
| `llm` | **any model behind an OpenAI-compatible `/chat/completions`**: Ollama, vLLM, llama.cpp server, LM Studio, OpenAI, OpenRouter, and others | `base_url`, `model`, optional `api_key_env` (the variable *name*; the key is never in the file) |
| `soro-http` | Soro-Kev pointer model via `soro-boro serve` (`POST /route`) | `url` |

- Every engine sees the same shortlist and returns the same `Pick`, so engines can be compared on SoroBench like for like.
- The LLM prompt is in the code (`engine::llm_messages`). The reply parser accepts JSON wrapped in prose or code fences, and rejects out-of-range indices.
- **Not verified against a real LLM yet:** there is no local model server on this machine and no API calls were made. Tests use a local fake that speaks the same protocol.

## 2. Gate: confidence never overrides side-effect policy
- A mutating or unannotated tool is **never auto-executed**, at any confidence, unless it is listed in `[router.gate] auto_execute`.
- A read-only tool runs only at confidence ≥ `exec_p` (default 0.95). Everything else is ASK, with the suggested tool and the top 3 candidates.

Evidence (`bench/sorobench_tools/abstain_calibration.py`, `policy_sim.py`):
- **The MiniLM cosine floor proposed in the review does not help.**
  - Out-of-catalog requests reach cosine 0.62 ("open a pull request" vs the git tools).
  - Floor 0.20: abstain recall stays 5/10 and 7/90 valid requests are wrongly blocked.
  - Floor 0.25: abstain recall 7/10, but 12/90 wrongly blocked. Not adopted.
- **Kev's confidence doesn't separate errors either.**
  - Wrong out-of-catalog picks come at p = 1.0 (`git_pull` for "open a PR"), 0.999 (`git_reset` for "restart the k8s pod"), and 0.999 (`navigate_page` for "page on-call").
  - Median p is 0.999 when Kev is right and 0.933 when it's wrong.
- **Policy simulation on Kev's 100 outputs, exec_p 0.95:**
  - **0 wrongly executed mutations.**
  - **0 out-of-catalog requests executed** (5 abstained, 5 asked).
  - 29 correct reads auto-executed.
  - 1 wrong read executed (harmless).
  - 59 ASK, 50 of them suggesting the right tool.
- So the safety guarantee comes from policy, not calibration. Calibration and abstention remain Kev-R2 work.
- Caveat: thresholds were examined on the same 100 rows (no held-out split).

## 3. In-process MiniLM in Rust (`soro-route`, feature `embed`)
- Pure-Rust candle on CPU, so no native runtime download. It loads `all-MiniLM-L6-v2` from `[router] model_dir`, `SORO_MODEL_DIR`, or the HF cache.
- **Exact parity with Python sentence-transformers:** cosine 1.000000 and max abs diff 0.0 on sampled queries. SoroBench R@1/5/16 = 64.4 / 87.8 / 96.7%, identical to Python.
- **Lazy:** the model loads on the first `soro route` or Mode B search only. Mode A and `audit` never load it.
- Latency on this laptop: load 188 ms, query p50 28 ms / p95 35 ms.
- Indexing is slow: 10 s for 102 cards. candle's CPU matmul is about 10× slower than PyTorch here. So **tool embeddings are cached on disk** (`.soro/embeddings.json`, keyed by the hash of each card's text), and only new or changed tools are embedded.
- **Mode B (`soro_find_tools`) now uses MiniLM.** SoroBench R@5 goes from 77.8% to 87.8%.

## 4. Binary sizes / feature flags (review guardrail)
| build | size | contents |
|---|---|---|
| default (`embed` + `remote`) | 10.7 MB | everything |
| `--no-default-features` | **2.85 MB** | proxy, guard, lock, WAL, audit, BM25 Mode B; no ML, no HTTP client |

Both builds pass the full e2e suite.

## 5. Distillation feasibility (review item): latency half done
- A MiniLM-L6-size cross-encoder over 16 (query, tool card) pairs, about 116 tokens each, fp32 on this laptop, takes **459–823 ms at 8 threads and ~2–3 s on 1 thread**. That is not the 50–150 ms the review estimated.
- It is compute-bound: about 80 GFLOP at roughly 100 GFLOP/s.
- int8 might give 2–3× (≈150–300 ms here). A desktop CPU could reach the review's range.
- **Conclusion:** a distilled 22–33M cross-encoder is viable for **desktop CPUs, or with a smaller k (8)**, but not clearly on this laptop.
- A **late-interaction (ColBERT-style) reranker** caches the tool-side token vectors per session, so each request encodes only the query (about as cheap as the MiniLM query, ~30 ms). That makes it the better distillation target for CPU.
- On menu-first Kev-R2 I agree with the review: it conflicts with per-query shortlists, the pointer head needs query-aware option states, and DeltaNet state caching is fragile. **Kev-R2 is replanned as distillation into a late-interaction student**, with relevance, `is_mutation` and `missing_required` heads. The teacher is Kev-0.8B/4B on GPU.

## 6. Ecosystem notes
`WEEK1_REPORT.md` is corrected: opencode `dev` does re-list on `list_changed`. Mode A plus two-tool Mode B stay; Mode C stays dropped.

## Tests
- 22 unit tests.
- e2e on the fake server: 19/19 on both builds.
- Real servers with the official SDK: 14/14 (Mode B now on MiniLM).
- **`route_engines.py`: 12/12.** The 5 SoroBench servers are replayed live behind soro (102 tools). Checks cover the MiniLM shortlist, the embedding cache, mutation → ASK, the LLM engine (model, `api_key_env` → bearer, null → ABSTAIN, clear error when the key variable is missing), the Kev HTTP engine, and a 0.999-confident delete still going to ASK.

## Still open
- **User actions:** pause or replace the HF Space; approve soro once in Claude Code.
- Run the `llm` engine against a real local model (e.g. Ollama with Qwen3-8B) and an API model on SoroBench, then compare with Kev on accuracy, abstention and latency per request.
- SoroBench v1: requests written by people who have not seen the tool schemas. v0 is a regression suite only.
- Kev-R2: late-interaction distillation spec and Kaggle run.
- Cached-cost harness (Mode A vs A plus client tool search vs B).
