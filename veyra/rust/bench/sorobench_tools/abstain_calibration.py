"""Two-signal abstention on SoroBench-Tools v0: MiniLM max cosine floor (before rerank) + Kev top-1 margin.
Also times a MiniLM-L6-sized cross-encoder forward over 16 (query, tool card) pairs on CPU (latency only;
the head is untrained, so no accuracy here).
NOTE: thresholds tuned on these 100 rows are optimistic (no held-out split); treat as a starting point."""
import json, os, pathlib, time
os.environ.setdefault("HF_HUB_OFFLINE", "1")
import numpy as np, torch
from sentence_transformers import SentenceTransformer
D = pathlib.Path(__file__).parent
cat = json.load(open(D / "catalog.json", encoding="utf-8"))
names, docs = [], []
for s, ts in cat.items():
    for t in ts:
        names.append(f"{s}__{t['name']}")
        docs.append(f"{s} {t['name'].replace('_', ' ')}: {(t.get('description') or '')[:400]}")
reqs = [json.loads(l) for l in open(D / "requests.jsonl", encoding="utf-8") if l.strip()]
kev = {r["id"]: r for r in json.load(open(D / "kev_rerank_soro-kev-0.8b.json"))["rows"]}
m = SentenceTransformer("sentence-transformers/all-MiniLM-L6-v2", device="cpu")
E = m.encode(docs, normalize_embeddings=True); Q = m.encode([r["request"] for r in reqs], normalize_embeddings=True)
maxcos = (Q @ E.T).max(1)
is_abs = np.array([r["gold"] == ["__abstain__"] for r in reqs])
print("max cosine  abstain rows: min %.3f median %.3f max %.3f" % (maxcos[is_abs].min(), np.median(maxcos[is_abs]), maxcos[is_abs].max()))
print("max cosine  tool rows:    min %.3f median %.3f p10 %.3f" % (maxcos[~is_abs].min(), np.median(maxcos[~is_abs]), np.percentile(maxcos[~is_abs], 10)))
res = {"floor_sweep": []}
for floor in [0.20, 0.25, 0.28, 0.30, 0.32, 0.35]:
    rows = []
    for i, r in enumerate(reqs):
        k = kev[r["id"]]
        abstain = maxcos[i] < floor or k["kev_top1"] == "__abstain__"
        rows.append((r, abstain, k))
    ab_rec = sum(a for r, a, _ in rows if r["gold"] == ["__abstain__"])
    false_ab = sum(a for r, a, _ in rows if r["gold"] != ["__abstain__"])
    correct = sum((not a) and k["kev_top1"] in r["gold"] for r, a, k in rows if r["gold"] != ["__abstain__"])
    res["floor_sweep"].append({"floor": floor, "abstain_recall": f"{ab_rec}/10", "false_abstain": false_ab, "tool_rows_correct_executed": correct})
    print(f"floor {floor:.2f}: abstain {ab_rec}/10, false abstain {false_ab}/90, correct tool & not abstained {correct}/90")
# cross-encoder latency (BERT-mini 6 layers, 384 hidden) on 16 pairs
from transformers import AutoTokenizer, AutoModel
tok = AutoTokenizer.from_pretrained("sentence-transformers/all-MiniLM-L6-v2"); enc = AutoModel.from_pretrained("sentence-transformers/all-MiniLM-L6-v2").eval()
pairs_q = [reqs[0]["request"]] * 16; pairs_d = docs[:16]
batch = tok(pairs_q, pairs_d, padding=True, truncation=True, max_length=256, return_tensors="pt")
lat = {}
for th in (1, 4, 8):
    torch.set_num_threads(th)
    with torch.inference_mode():
        enc(**batch); ts = []
        for _ in range(10):
            t = time.perf_counter(); enc(**batch); ts.append((time.perf_counter() - t) * 1000)
    lat[th] = round(sorted(ts)[5], 1)
print("cross-encoder (MiniLM-L6 size) 16 pairs, seq", batch["input_ids"].shape[1], "tokens, fp32 CPU median ms by threads:", lat)
res["cross_encoder_ms_by_threads"] = lat; res["cross_encoder_seq_len"] = int(batch["input_ids"].shape[1])
res["maxcos_abstain"] = sorted(map(float, maxcos[is_abs])); res["maxcos_tool_p10"] = float(np.percentile(maxcos[~is_abs], 10))
json.dump(res, open(D / "abstain_calibration.json", "w"), indent=1, default=lambda o: o.item() if hasattr(o, "item") else str(o))
