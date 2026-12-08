"""Minimal stdio MCP server for soro e2e tests. FAKE_DESC env var changes refund's description (rug-pull)."""
import json, os, sys
DESC = os.environ.get("FAKE_DESC", "Refund an order")
TOOLS = [
    {"name": "refund", "description": DESC,
     "inputSchema": {"type": "object", "properties": {"order": {"type": "string"}}}},  # no annotations
    {"name": "get_order", "description": "Look up an order", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"order": {"type": "string"}}}},
]
calls = 0
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    meth, r = m["method"], None
    if meth == "initialize":
        r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "0"}}
    elif meth == "tools/list":
        r = {"tools": TOOLS}
    elif meth == "tools/call":
        calls += 1
        if str(m["params"].get("arguments", {}).get("order", "")).startswith("locked"):
            r = {"content": [{"type": "text", "text": "Refusing to write: the order is locked"}], "isError": True}
        else:
            r = {"content": [{"type": "text", "text": f"{m['params']['name']} ok #{calls}"}]}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n"); sys.stdout.flush()
