"""Serve a saved tools/list JSON file over stdio MCP (for audit parity tests)."""
import json, sys
raw = json.load(open(sys.argv[1], encoding="utf-8"))
tools = raw.get("result", raw).get("tools", [])
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    r = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "replay", "version": "0"}} \
        if m["method"] == "initialize" else {"tools": tools} if m["method"] == "tools/list" else {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}) + "\n"); sys.stdout.flush()
