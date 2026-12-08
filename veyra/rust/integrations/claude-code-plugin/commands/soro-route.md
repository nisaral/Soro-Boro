---
description: Route a plain-language request through `soro route` to inspect top candidate tools and gate decision without executing
argument-hint: <request>
allowed-tools: Bash(soro:*)
---

Run `soro route "$ARGUMENTS" --json` and report the chosen candidate shortlist, confidence score, and deterministic gate decision (`EXECUTE`, `ASK`, or `ABSTAIN`). Do not execute mutating tools directly from this inspection command.
