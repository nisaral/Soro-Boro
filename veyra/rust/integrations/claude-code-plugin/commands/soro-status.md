---
description: Show Soro doctor status, WAL hash-chain verification, recent blocked events, and lock status
allowed-tools: Bash(soro:*)
---

Run `soro doctor claude-code` and `soro wal verify` in the current project directory, then summarize:
1. Whether `.mcp.json`, `.claude/settings.json`, `soro.toml`, and `soro.lock` are healthy.
2. How many records are in `.soro/wal.jsonl` and whether the hash chain verified intact.
3. Any unpinned or changed tools reported by `soro tools`.
