---
description: Review Soro tool-pinning diffs (`soro lock --diff`) before accepting any updated MCP tool schema
allowed-tools: Bash(soro:*)
---

Run `soro lock --diff` and `soro audit` in the current project directory.
Do NOT run `soro lock --accept` or `--accept-all` automatically. Present every added, changed, or removed tool signature and wait for the user's explicit instruction on which tool(s) to accept.
