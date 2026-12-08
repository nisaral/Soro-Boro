"""Compare shortlist stages on SoroBench-Tools v0: BM25 (from the Rust runner), MiniLM bi-encoder, and
reciprocal-rank fusion. Recall@k of the gold tool on non-abstain rows; the ceiling for any reranker.
  SOROBENCH_DUMP=bench/sorobench_tools/bm25_ranks.json cargo run --release -p soro-route --example sorobench
  python bench/sorobench_tools/semantic_shortlist.py
"""
import json, os, pathlib, time
os.environ.setdefault("HF_HUB_OFFLINE", "1")
from sentence_transformers import SentenceTransformer
D = pathlib.Path(__file__).parent
cat = json.load(open(D / "catalog.json", encoding="utf-8"))
names, docs = [], []
for s, ts in cat.items():
    for t in ts:
        names.append(f"{s}__{t['name']}")
        docs.append(f"{s} {t['name'].replace('_', ' ')}: {(t.get('description') or '')[:400]}")
reqs = [json.loads(l) for l in open(D / "requests.jsonl", encoding="utf-8") if l.strip()]
reqs = [r for r in reqs if r["gold"] != ["__abstain__"]]
bm25 = json.load(open(D / "bm25_ranks.json"))
m = SentenceTransformer("sentence-transformers/all-MiniLM-L6-v2", device="cpu")
t = time.perf_counter(); E = m.encode(docs, normalize_embeddings=True); t_docs = time.perf_counter() - t
Q = m.encode([r["request"] for r in reqs], normalize_embeddings=True)
t = time.perf_counter()
for r in reqs[:50]: m.encode([r["request"]], normalize_embeddings=True)
t_q = (time.perf_counter() - t) / 50 * 1000
sim = Q @ E.T
def rrf(*ranks, k=60):
    sc = {}
    for rk in ranks:
        for i, n in enumerate(rk): sc[n] = sc.get(n, 0) + 1 / (k + i + 1)
    return sorted(sc, key=lambda n: -sc[n])
rows = {"bm25": [], "minilm": [], "rrf": []}
for qi, r in enumerate(reqs):
    dense = [names[i] for i in (-sim[qi]).argsort()]
    for key, rk in (("bm25", bm25[r["id"]]), ("minilm", dense), ("rrf", rrf(bm25[r["id"]], dense))):
        rows[key].append((r, next((i for i, n in enumerate(rk) if n in r["gold"]), 999)))
out = {"n": len(reqs), "catalog": len(names), "minilm_index_s": round(t_docs, 2), "minilm_query_ms": round(t_q, 1), "recall": {}}
print(f"{len(reqs)} requests, {len(names)} tools; MiniLM: index {t_docs:.2f}s, query {t_q:.1f} ms (CPU)")
print(f"{'stage':<8}{'cat':<10}" + "".join(f"{'R@'+str(k):>8}" for k in (1, 5, 16, 32)))
for key, rr in rows.items():
    for c in ("ALL", "direct", "confuser"):
        sub = [p for r, p in rr if c == "ALL" or r["cat"] == c]
        rec = {k: round(100 * sum(p < k for p in sub) / len(sub), 1) for k in (1, 5, 16, 32)}
        out["recall"][f"{key}/{c}"] = rec
        print(f"{key:<8}{c:<10}" + "".join(f"{rec[k]:>7}%" for k in rec))
miss = [r["id"] for r, p in rows["rrf"] if p >= 16]
print("rrf misses @16:", miss)
out["rrf_miss16"] = miss
json.dump(out, open(D / "shortlist_results.json", "w"), indent=1)
