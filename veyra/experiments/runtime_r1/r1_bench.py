"""R1 gate for the Soro runtime plan (veyra/docs/SORO_RUNTIME_PLAN.md, section 6).

Measures, on CPU:
  1. PyTorch fp32 single-pass prefill latency of Soro-Kev at 16 / 32 / 64 tools (+ __abstain__),
     with the tool cards taken from the real held-out dataset (descriptions capped at 400 chars as in serving).
  2. Whether the model exports to ONNX (backbone with LoRA merged + pointer head as one graph),
     and if so: onnxruntime CPU latency and parity against PyTorch.

Usage:
  python veyra/experiments/runtime_r1/r1_bench.py --ckpt releases/soro-kev-0.8b --out reports/runtime_r1/r1_0.8b.json
"""
from __future__ import annotations

import argparse
import json
import os
import platform
import random
import statistics
import sys
import time
import traceback
from pathlib import Path

os.environ.setdefault("HF_HUB_OFFLINE", "1")
os.environ.setdefault("TRANSFORMERS_OFFLINE", "1")

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "veyra" / "python" / "src"))

import torch  # noqa: E402

from soro.routing.kev_local import TRAIN_ROUTE_INSTRUCTIONS, route_state  # noqa: E402
from soro.routing.kev_model import load_soro_kev_checkpoint  # noqa: E402

DATA = ROOT / "releases" / "soro-universal-tool-harness" / "val_external_heldout.jsonl"


def tool_pool() -> tuple[list[tuple[str, str]], list[str]]:
    tools: dict[str, str] = {}
    queries: list[str] = []
    for line in DATA.open(encoding="utf-8"):
        row = json.loads(line)
        queries.append(row["state"])
        for k, v in row["questions"]["tool_route"]["criteria"].items():
            if k != "__abstain__":
                tools.setdefault(k, v)
    return sorted(tools.items()), queries


def menu(pool, n, rng):
    picked = rng.sample(pool, n)
    crit = {k: v for k, v in picked}
    crit["__abstain__"] = "None of the listed tools fit the user request."
    return crit


def pct(xs, p):
    xs = sorted(xs)
    i = min(len(xs) - 1, max(0, int(round(p / 100 * (len(xs) - 1)))))
    return xs[i]


class PointerGraph(torch.nn.Module):
    """input_ids (1,L), q_idx (), opt_idx (K,) -> logits (K,). Backbone LoRA must already be merged."""

    def __init__(self, model):
        super().__init__()
        self.backbone = model.backbone
        self.q_proj_head = model.q_proj_head
        self.opt_proj_head = model.opt_proj_head
        self.register_buffer("scale_over_temp", torch.tensor(
            (1.0 / model.proj_dim ** 0.5) / (float(torch.exp(model.log_temp)) + 1e-4)))

    def forward(self, input_ids, q_idx, opt_idx):
        out = self.backbone(input_ids=input_ids)
        h = out.last_hidden_state if hasattr(out, "last_hidden_state") else out[0]
        h = h[0].float()
        q = self.q_proj_head(h[q_idx].unsqueeze(0))
        k = self.opt_proj_head(h[opt_idx])
        return (k @ q.squeeze(0)) * self.scale_over_temp


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ckpt", default=str(ROOT / "releases" / "soro-kev-0.8b"))
    ap.add_argument("--out", default=str(ROOT / "reports" / "runtime_r1" / "r1_0.8b.json"))
    ap.add_argument("--sizes", default="16,32,64")
    ap.add_argument("--menus", type=int, default=5, help="distinct menus per size")
    ap.add_argument("--repeats", type=int, default=3, help="timed runs per menu (after 1 warmup)")
    ap.add_argument("--threads", type=int, default=0)
    ap.add_argument("--skip-onnx", action="store_true")
    args = ap.parse_args()

    if args.threads:
        torch.set_num_threads(args.threads)
    rng = random.Random(42)
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    result: dict = {
        "ckpt": args.ckpt,
        "torch": torch.__version__,
        "threads": torch.get_num_threads(),
        "cpu": platform.processor(),
        "platform": platform.platform(),
        "note": "single forward pass per menu, no 6-tool chunking; descriptions capped at 400 chars as in serving",
        "pytorch_cpu_fp32": {},
    }

    t0 = time.perf_counter()
    model, _temp = load_soro_kev_checkpoint(args.ckpt, device="cpu")
    model.eval()
    result["load_seconds"] = round(time.perf_counter() - t0, 2)
    result["backbone_class"] = type(model.backbone).__name__
    pool, queries = tool_pool()
    result["tool_pool_size"] = len(pool)

    packs = {}
    for n in [int(s) for s in args.sizes.split(",")]:
        lat, toks = [], []
        packs[n] = []
        for _ in range(args.menus):
            crit = menu(pool, n, rng)
            q = rng.choice(queries).replace("User Request: ", "")
            pack = model._encode_choice(route_state(q), TRAIN_ROUTE_INSTRUCTIONS, crit, max_seq_len=100_000)
            packs[n].append(pack)
            toks.append(len(pack[0]))
            with torch.inference_mode():
                model._pointer_logits(*pack)  # warmup
                for _ in range(args.repeats):
                    s = time.perf_counter()
                    model._pointer_logits(*pack)
                    lat.append((time.perf_counter() - s) * 1000)
        result["pytorch_cpu_fp32"][str(n)] = {
            "tokens_mean": round(statistics.mean(toks)),
            "tokens_max": max(toks),
            "p50_ms": round(pct(lat, 50), 1),
            "p95_ms": round(pct(lat, 95), 1),
            "n_timed": len(lat),
        }
        print(n, result["pytorch_cpu_fp32"][str(n)], flush=True)
        out_path.write_text(json.dumps(result, indent=1))

    if args.skip_onnx:
        return 0

    # ---------------- ONNX export attempt
    onnx_info: dict = {}
    result["onnx"] = onnx_info
    try:
        bb = model.backbone
        if hasattr(bb, "merge_and_unload"):
            model.backbone = bb.merge_and_unload()
            onnx_info["lora_merged"] = True
        graph = PointerGraph(model).eval()
        pack = packs[min(packs)][0]
        ids = torch.tensor([pack[0]], dtype=torch.long)
        qi = torch.tensor(pack[1], dtype=torch.long)
        oi = torch.tensor(pack[2], dtype=torch.long)
        with torch.inference_mode():
            ref = graph(ids, qi, oi)
            ref_model = model._pointer_logits(*pack)[0]
        onnx_info["merged_vs_unmerged_max_abs_diff"] = float((ref - ref_model).abs().max())
        onnx_path = out_path.parent / (Path(args.ckpt).name + ".onnx")
        s = time.perf_counter()
        torch.onnx.export(
            graph, (ids, qi, oi), str(onnx_path),
            input_names=["input_ids", "q_idx", "opt_idx"], output_names=["logits"],
            dynamic_axes={"input_ids": {1: "seq"}, "opt_idx": {0: "k"}, "logits": {0: "k"}},
            opset_version=18, dynamo=False,
        )
        onnx_info["export_seconds"] = round(time.perf_counter() - s, 1)
        onnx_info["exported"] = True
        onnx_info["file_mb"] = round(sum(p.stat().st_size for p in onnx_path.parent.glob(onnx_path.name + "*")) / 1e6, 1)
    except Exception as exc:
        onnx_info["exported"] = False
        onnx_info["error"] = f"{type(exc).__name__}: {str(exc)[:1500]}"
        onnx_info["trace_tail"] = traceback.format_exc()[-2500:]
        out_path.write_text(json.dumps(result, indent=1))
        print("ONNX export failed:", onnx_info["error"][:400])
        return 0

    try:
        import numpy as np
        import onnxruntime as ort

        sess = ort.InferenceSession(str(onnx_path), providers=["CPUExecutionProvider"])
        onnx_info["ort"] = ort.__version__
        diffs, timing = [], {}
        for n, plist in packs.items():
            lat = []
            for pack in plist:
                feeds = {"input_ids": np.array([pack[0]], dtype=np.int64),
                         "q_idx": np.array(pack[1], dtype=np.int64),
                         "opt_idx": np.array(pack[2], dtype=np.int64)}
                got = sess.run(None, feeds)[0]
                with torch.inference_mode():
                    want = graph(torch.tensor(feeds["input_ids"]), torch.tensor(feeds["q_idx"]),
                                 torch.tensor(feeds["opt_idx"])).numpy()
                diffs.append(float(np.abs(got - want).max()))
                for _ in range(args.repeats):
                    s = time.perf_counter()
                    sess.run(None, feeds)
                    lat.append((time.perf_counter() - s) * 1000)
            timing[str(n)] = {"p50_ms": round(pct(lat, 50), 1), "p95_ms": round(pct(lat, 95), 1)}
            print("ort", n, timing[str(n)], flush=True)
        onnx_info["ort_cpu_fp32"] = timing
        onnx_info["parity_max_abs_diff"] = max(diffs)
    except Exception as exc:
        onnx_info["ort_error"] = f"{type(exc).__name__}: {str(exc)[:1500]}"
    out_path.write_text(json.dumps(result, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
