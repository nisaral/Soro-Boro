"""R1 follow-up: is the slow CPU prefill the Gated DeltaNet fallback, or model size?

Times one prefill (no LoRA, no head: they add <1% compute) of each cached base backbone at the token
lengths that 16 / 32 / 64-tool menus produce (~770 / ~1500 / ~3000 tokens), on CPU and, if present, CUDA.

  python veyra/experiments/runtime_r1/r1_backbone_probe.py --out reports/runtime_r1/r1_backbone_probe.json
"""
from __future__ import annotations

import argparse
import json
import os
import time

os.environ.setdefault("HF_HUB_OFFLINE", "1")
os.environ.setdefault("TRANSFORMERS_OFFLINE", "1")

import torch  # noqa: E402
from transformers import AutoModelForCausalLM  # noqa: E402


def time_prefill(model, n_tokens: int, device: str, repeats: int) -> list[float]:
    ids = torch.randint(100, 20000, (1, n_tokens), device=device)
    out = []
    with torch.inference_mode():
        model(input_ids=ids)  # warmup
        for _ in range(repeats):
            if device == "cuda":
                torch.cuda.synchronize()
            t = time.perf_counter()
            model(input_ids=ids)
            if device == "cuda":
                torch.cuda.synchronize()
            out.append(round((time.perf_counter() - t) * 1000, 1))
    return out


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--models", default="Qwen/Qwen3-0.6B-Base,Qwen/Qwen3.5-0.8B-Base")
    ap.add_argument("--lengths", default="768,1500,3000")
    ap.add_argument("--repeats", type=int, default=3)
    ap.add_argument("--slow-cap-ms", type=float, default=20000, help="stop longer lengths once a run exceeds this")
    a = ap.parse_args()

    res = {"torch": torch.__version__, "threads": torch.get_num_threads(), "cuda": torch.cuda.is_available(), "runs": []}
    if torch.cuda.is_available():
        res["gpu"] = torch.cuda.get_device_name(0)
    devices = ["cpu"] + (["cuda"] if torch.cuda.is_available() else [])
    for name in a.models.split(","):
        for dev in devices:
            dtype = torch.float32 if dev == "cpu" else torch.float16
            t0 = time.perf_counter()
            model = AutoModelForCausalLM.from_pretrained(name, dtype=dtype).to(dev).eval()
            load = round(time.perf_counter() - t0, 1)
            for n in map(int, a.lengths.split(",")):
                reps = a.repeats
                ms = time_prefill(model, n, dev, reps)
                row = {"model": name, "device": dev, "dtype": str(dtype), "tokens": n, "ms": ms,
                       "median_ms": sorted(ms)[len(ms) // 2], "load_s": load}
                print(json.dumps(row), flush=True)
                res["runs"].append(row)
                with open(a.out, "w") as f:
                    json.dump(res, f, indent=1)
                if row["median_ms"] > a.slow_cap_ms:
                    print(f"  {name} on {dev}: over {a.slow_cap_ms} ms, skipping longer inputs", flush=True)
                    break
            del model
            if dev == "cuda":
                torch.cuda.empty_cache()


if __name__ == "__main__":
    main()
