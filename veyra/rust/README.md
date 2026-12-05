# soro (Rust runtime, v0.3-dev)

A single-binary MCP proxy that sits between your coding agent and your MCP servers:

- **One endpoint, many servers.** Tools are exposed as `<server>__<tool>`. The list is fixed for the session (prompt-cache safe).
- **`soro.lock` pinning.** Tool name + description + input schema are hashed. If a server later changes a pinned tool (rug-pull, injected instructions), the tool is hidden and calls are blocked until you review `soro lock --diff`.
- **Mutation guard.** Duplicate side-effecting calls inside a window are blocked and the agent gets the earlier result; concurrent copies are refused; identical reads repeated with nothing in between are stopped; per-session call budget. Tools with no `readOnlyHint`/`destructiveHint` are treated as mutations.
- **Hash-chained WAL.** Intent/outcome records for every mutating call; replayed on restart so a retry after a crash is still caught. `soro wal verify` detects edits.
- **Static audit.** `soro audit` flags missing hints, read-only tools whose names say otherwise, and destructive descriptions without `destructiveHint`.

No model is needed for any of the above. Soro-Kev reranking (large catalogs) arrives in v0.4.

## Build

```
cargo build --release      # target/release/soro(.exe), ~2.4 MB
cargo test --workspace
python tests/e2e/run_e2e.py <abs path to soro binary>
python tests/e2e/audit_parity.py <soro> <standalone/soro-audit/src> <standalone/soro-audit>
```

## Use

`soro.toml`:

```toml
[[server]]
name = "fs"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/project"]

[[server]]
name = "github"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "..." }

[guard]
window_sec = 120
max_identical_reads = 5
max_calls = 500

[proxy]
mode = "static"       # static: every tool, fixed per session | find: soro_find_tools + soro_call

[lock]
on_change = "block"   # block | warn
on_new = "warn"
```

```
soro tools            # every tool, its side-effect class, and lock state
soro lock             # pin new tools; changed tools stay blocked until --accept <tool> / --accept-all
soro lock --diff      # show what changed
soro audit            # static annotation audit
soro proxy            # serve MCP on stdio
soro wal verify
```

Point the agent at the proxy, e.g. Claude Code `.mcp.json`:

```json
{ "mcpServers": { "soro": { "command": "soro", "args": ["-c", "/abs/path/soro.toml", "proxy"] } } }
```

## Layout

| crate | contents |
|---|---|
| `soro-core` | config, tool cards + canonical hashing, `soro.lock`, guard, WAL, trace, static audit |
| `soro-mcp` | stdio upstream client, aggregating proxy server |
| `soro-route` | BM25 shortlist; `Reranker` trait for Soro-Kev (v0.4) |
| `soro-cli` | the `soro` binary |

## Benchmarks

`bench/sorobench_tools/`: 102 real tools from 5 servers, 100 requests. See `veyra/docs/WEEK2_REPORT.md`.

```
SOROBENCH_DUMP=bench/sorobench_tools/bm25_ranks.json cargo run --release -p soro-route --example sorobench
python bench/sorobench_tools/semantic_shortlist.py
python bench/sorobench_tools/kev_rerank.py --ckpt <releases/soro-kev-0.8b>
python tests/real/real_servers.py <abs path to soro binary>
```

## Known limits (v0.3)

- stdio only (no Streamable HTTP yet). Upstream resources/prompts are not proxied.
- Upstream `notifications/tools/list_changed` is ignored by design (static session profile); restart to pick up changes.
- Guard state is per proxy process; WAL replay covers restarts within `window_sec`.
- Audit is static only; the sandboxed two-call behavioural check is still in the Python `soro-audit`.
