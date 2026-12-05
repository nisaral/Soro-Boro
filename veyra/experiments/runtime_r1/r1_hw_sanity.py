"""Is this machine delivering normal throughput? fp32 matmul GFLOP/s on CPU (by thread count) and GPU,
plus power state. If CPU GFLOP/s is far below spec, R1 latencies here are not representative."""
import json, os, sys, time
import torch

def gflops(dev, n=2048, reps=10, dtype=torch.float32):
    a = torch.randn(n, n, device=dev, dtype=dtype); b = torch.randn(n, n, device=dev, dtype=dtype)
    a @ b
    if dev == "cuda": torch.cuda.synchronize()
    t = time.perf_counter()
    for _ in range(reps): a @ b
    if dev == "cuda": torch.cuda.synchronize()
    return round(2 * n**3 * reps / (time.perf_counter() - t) / 1e9, 1)

res = {"torch": torch.__version__, "default_threads": torch.get_num_threads(), "cpu_count": os.cpu_count(), "cpu": {}}
for th in sorted({1, 4, 6, 8, torch.get_num_threads()}):
    torch.set_num_threads(th); res["cpu"][th] = gflops("cpu")
if torch.cuda.is_available():
    res["cuda_fp32"] = gflops("cuda", 4096); res["cuda_fp16"] = gflops("cuda", 4096, dtype=torch.float16)
try:
    import subprocess
    res["power"] = subprocess.run(["powercfg", "/getactivescheme"], capture_output=True, text=True).stdout.strip()
    res["battery"] = subprocess.run(["powershell", "-NoProfile", "-c",
        "(Get-CimInstance Win32_Battery | Select-Object -First 1).BatteryStatus"], capture_output=True, text=True).stdout.strip()
except Exception as e:
    res["power_error"] = str(e)
print(json.dumps(res, indent=1))
if len(sys.argv) > 1:
    open(sys.argv[1], "w").write(json.dumps(res, indent=1))
