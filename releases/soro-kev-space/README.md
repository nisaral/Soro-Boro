---
title: Soro-Kev Tool Router
colorFrom: gray
colorTo: blue
sdk: gradio
sdk_version: 6.30.0
app_file: app.py
pinned: false
license: apache-2.0
---

# Soro-Kev: Calibration-Aware System-One Tool Router Demo

This Hugging Face Space demonstrates the routing interface over a catalog of 114 tools spanning MCP, REST APIs, Developer Toolchains, Cloud Infrastructure, and Business Systems.

> **What this demo actually runs.** The Space does **not** load the Soro-Kev weights. `app.py` scores tools with a hashed bag-of-words similarity plus name/description token boosts, applies a fixed softmax temperature (0.20) over the top 8 plus an `__abstain__` option, and builds a cumulative-probability set at the chosen alpha. That set is a top-mass heuristic, not split-conformal prediction, and it has no coverage guarantee. Use the model repos below, or `SoroHarness` in the GitHub repo, to run the neural pointer scorer.
>
> `SoroHarness.route()` in the GitHub repo **does** apply the checkpoint's calibrated `q_hat` by default (prediction set `S = {i : p_i >= 1 - q_hat}`). Even there, the nominal 90% coverage is only meaningful for menus like the calibration menus: for more than 16 tools a lexical shortlist runs first and can drop the right tool before the calibrated scorer sees it.

- **Model Weights**: [nisaralll/soro-kev-4b](https://huggingface.co/nisaralll/soro-kev-4b) and [nisaralll/soro-kev-0.8b](https://huggingface.co/nisaralll/soro-kev-0.8b)
- **Dataset**: [nisaralll/soro-universal-tool-harness](https://huggingface.co/datasets/nisaralll/soro-universal-tool-harness)
- **GitHub**: [nisaral/Soro-Boro](https://github.com/nisaral/Soro-Boro)
