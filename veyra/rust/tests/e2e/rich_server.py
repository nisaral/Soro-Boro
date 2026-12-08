"""Stdio MCP server with tools, resources, resource templates and prompts, for soro e2e tests.

`crash` exits the process mid-call (tests upstream restart). The `note` tool's description is read
from the file named by RICH_DESC_FILE at startup, so a test can change it between restarts (rug-pull
at restart). Every start appends a line to RICH_STARTS_FILE.
"""
import json, os, sys

desc_file = os.environ.get("RICH_DESC_FILE")
desc = open(desc_file).read().strip() if desc_file and os.path.exists(desc_file) else "Save a note"
if os.environ.get("RICH_STARTS_FILE"):
    with open(os.environ["RICH_STARTS_FILE"], "a") as f:
        f.write("start\n")
NAME = os.environ.get("RICH_NAME", "rich")
TOOLS = [
    {"name": "note", "description": desc, "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
    {"name": "write_file", "description": "Write a text file", "annotations": {"destructiveHint": False, "readOnlyHint": False},
     "inputSchema": {"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}, "required": ["path", "content"]}},
    {"name": "lookup", "description": "Look something up", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}},
    {"name": "crash", "description": "Exit the server", "annotations": {"readOnlyHint": True},
     "inputSchema": {"type": "object"}},
]
RES = [{"uri": f"mem://{NAME}/readme", "name": "readme", "description": "The readme", "mimeType": "text/plain"}]
TPL = [{"uriTemplate": f"mem://{NAME}/notes/{{id}}", "name": "note-by-id"}]
PROMPTS = [{"name": "summarize", "description": "Summarize text", "arguments": [{"name": "text", "required": True}]}]

for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m:
        continue
    meth, p, r, err = m["method"], m.get("params") or {}, None, None
    if meth == "initialize":
        r = {"protocolVersion": "2025-06-18", "serverInfo": {"name": NAME, "version": "0"},
             "capabilities": {"tools": {}, "resources": {}, "prompts": {}}}
    elif meth == "tools/list":
        r = {"tools": TOOLS}
    elif meth == "tools/call":
        if p["name"] == "crash":
            sys.exit(3)
        if p["name"] == "write_file":
            a = p.get("arguments") or {}
            os.makedirs(os.path.dirname(a["path"]) or ".", exist_ok=True)
            with open(a["path"], "w", encoding="utf-8") as f:
                f.write(a["content"])
            r = {"content": [{"type": "text", "text": f"wrote {a['path']}"}]}
        else:
            r = {"content": [{"type": "text", "text": f"saved pid={os.getpid()}"}]}
    elif meth == "resources/list":
        r = {"resources": RES}
    elif meth == "resources/templates/list":
        r = {"resourceTemplates": TPL}
    elif meth == "resources/read":
        uri = p["uri"]
        if uri == RES[0]["uri"] or uri.startswith(f"mem://{NAME}/notes/"):
            r = {"contents": [{"uri": uri, "mimeType": "text/plain", "text": f"{NAME} content of {uri}"}]}
        else:
            err = {"code": -32002, "message": f"no such resource {uri}"}
    elif meth == "prompts/list":
        r = {"prompts": PROMPTS}
    elif meth == "prompts/get":
        if p["name"] != "summarize":
            err = {"code": -32602, "message": "unknown prompt"}
        else:
            text = (p.get("arguments") or {}).get("text", "")
            r = {"messages": [{"role": "user", "content": {"type": "text", "text": f"[{NAME}] Summarize: {text}"}}]}
    else:
        err = {"code": -32601, "message": "method not found"}
    out = {"jsonrpc": "2.0", "id": m["id"]}
    out.update({"error": err} if err else {"result": r})
    sys.stdout.write(json.dumps(out) + "\n")
    sys.stdout.flush()
