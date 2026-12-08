"""Soro-Kev as reranker on SoroBench-Tools v0: MiniLM top-16 shortlist + __abstain__ -> Kev pointer head.

Answers: does Kev beat the model-free baselines (MiniLM top-1, RRF top-1) on a real 102-tool, 5-server
catalog it was not trained on, and does it abstain on the 10 out-of-catalog requests?
  python bench/sorobench_tools/kev_rerank.py --ckpt <releases/soro-kev-0.8b> [--device cuda]
"""
import argparse, json, os, pathlib, sys, time
os.environ.setdefault("HF_HUB_OFFLINE", "1"); os.environ.setdefault("TRANSFORMERS_OFFLINE", "1")
import torch
from sentence_transformers import SentenceTransformer

D = pathlib.Path(__file__).parent
ROOT = D.parents[3]
sys.path.insert(0, str(ROOT / "veyra" / "python" / "src"))
from soro.routing.kev_local import TRAIN_ROUTE_INSTRUCTIONS, route_state  # noqa: E402
from soro.routing.kev_model import load_soro_kev_checkpoint  # noqa: E402

ap = argparse.ArgumentParser()
ap.add_argument("--ckpt", default=str(ROOT / "releases" / "soro-kev-0.8b"))
ap.add_argument("--device", default="cuda" if torch.cuda.is_available() else "cpu")
ap.add_argument("--k", type=int, default=16)
a = ap.parse_args()

cat = json.load(open(D / "catalog.json", encoding="utf-8"))
names, desc = [], {}
for s, ts in cat.items():
    for t in ts:
        n = f"{s}__{t['name']}"; names.append(n); desc[n] = (t.get("description") or "")[:400]
reqs = [json.loads(l) for l in open(D / "requests.jsonl", encoding="utf-8") if l.strip()]

st = SentenceTransformer("sentence-transformers/all-MiniLM-L6-v2", device="cpu")
E = st.encode([f"{n.split('__')[0]} {n.split('__')[1].replace('_', ' ')}: {desc[n]}" for n in names], normalize_embeddings=True)
Q = st.encode([r["request"] for r in reqs], normalize_embeddings=True)
sim = Q @ E.T

model, temp = load_soro_kev_checkpoint(a.ckpt, device=a.device)
model.eval()
q_hat = float(getattr(model, "q_hat", 0) or json.load(open(pathlib.Path(a.ckpt) / "config.json")).get("q_hat", 0.9518)) \
    if (pathlib.Path(a.ckpt) / "config.json").exists() else 0.9518

rows, lat = [], []
with torch.inference_mode():
    for qi, r in enumerate(reqs):
        short = [names[i] for i in (-sim[qi]).argsort()[: a.k]]
        crit = {n: desc[n] for n in short}
        crit["__abstain__"] = "None of the listed tools fit the user request."
        pack = model._encode_choice(route_state(r["request"]), TRAIN_ROUTE_INSTRUCTIONS, crit, max_seq_len=100_000)
        if a.device == "cuda": torch.cuda.synchronize()
        t = time.perf_counter()
        logits, keys = model._pointer_logits(*pack)
        if a.device == "cuda": torch.cuda.synchronize()
        lat.append((time.perf_counter() - t) * 1000)
        p = torch.softmax(logits.float(), dim=0).tolist()
        order = sorted(range(len(keys)), key=lambda i: -p[i])
        top = keys[order[0]]
        S = [keys[i] for i in order if p[i] >= 1 - q_hat]
        rows.append({"id": r["id"], "cat": r["cat"], "gold": r["gold"], "in_shortlist": any(g in short for g in r["gold"]),
                     "kev_top1": top, "p_top1": round(p[order[0]], 3), "set_size": len([s for s in S if s != "__abstain__"]),
                     "minilm_top1": short[0], "tokens": len(pack[0])})

def acc(sel, key):
    return f"{sum(r[key] in r['gold'] for r in sel)}/{len(sel)} ({100*sum(r[key] in r['gold'] for r in sel)/max(1,len(sel)):.1f}%)"
tool_rows = [r for r in rows if r["gold"] != ["__abstain__"]]
abst = [r for r in rows if r["gold"] == ["__abstain__"]]
lat.sort()
summary = {
    "ckpt": a.ckpt, "device": a.device, "k": a.k, "q_hat": q_hat,
    "latency_ms_p50": round(lat[len(lat) // 2], 1), "latency_ms_p95": round(lat[int(len(lat) * .95)], 1),
    "tokens_mean": round(sum(r["tokens"] for r in rows) / len(rows)),
    "tool_rows": len(tool_rows), "gold_in_shortlist": sum(r["in_shortlist"] for r in tool_rows),
    "kev_top1": acc(tool_rows, "kev_top1"), "minilm_top1": acc(tool_rows, "minilm_top1"),
    "kev_top1_direct": acc([r for r in tool_rows if r["cat"] == "direct"], "kev_top1"),
    "kev_top1_confuser": acc([r for r in tool_rows if r["cat"] == "confuser"], "kev_top1"),
    "minilm_top1_confuser": acc([r for r in tool_rows if r["cat"] == "confuser"], "minilm_top1"),
    "kev_false_abstain_on_tool_rows": sum(r["kev_top1"] == "__abstain__" for r in tool_rows),
    "kev_abstain_correct": f"{sum(r['kev_top1'] == '__abstain__' for r in abst)}/{len(abst)}",
}
print(json.dumps(summary, indent=1))
name = pathlib.Path(a.ckpt).name
json.dump({"summary": summary, "rows": rows}, open(D / f"kev_rerank_{name}.json", "w"), indent=1)
