"""v0.3 done-criterion: soro in front of 3 real MCP servers, driven by the official MCP Python SDK client.

Uses servers already in the npx cache (npx --offline): filesystem, memory, everything. No downloads.
  python tests/real/real_servers.py <abs path to soro binary>
"""
import asyncio, json, pathlib, sys, tempfile
from mcp import ClientSession, StdioServerParameters
from mcp.client.stdio import stdio_client

SORO = sys.argv[1]
d = pathlib.Path(tempfile.mkdtemp(prefix="soro-real-"))
(d / "work").mkdir()
(d / "work" / "hello.txt").write_text("hello from soro\n")
npx = "npx.cmd" if sys.platform == "win32" else "npx"
(d / "soro.toml").write_text(f'''
[[server]]
name = "fs"
command = "{npx}"
args = ["--offline", "-y", "@modelcontextprotocol/server-filesystem", {json.dumps(str(d / "work"))}]

[[server]]
name = "memory"
command = "{npx}"
args = ["--offline", "-y", "@modelcontextprotocol/server-memory"]
env = {{ MEMORY_FILE_PATH = {json.dumps(str(d / "memory.json"))} }}

[[server]]
name = "everything"
command = "{npx}"
args = ["--offline", "-y", "@modelcontextprotocol/server-everything"]
''')
ok = True
def check(c, what):
    global ok; ok &= bool(c); print(("PASS " if c else "FAIL ") + what, flush=True)

async def main():
    params = StdioServerParameters(command=SORO, args=["-c", str(d / "soro.toml"), "proxy"])
    async with stdio_client(params) as (r, w):
        async with ClientSession(r, w) as s:
            init = await s.initialize()
            check(init.server_info.name == "soro", "official SDK client initializes against soro")
            tools = (await s.list_tools()).tools
            names = {t.name for t in tools}
            servers = {n.split("__")[0] for n in names}
            check(servers == {"fs", "memory", "everything"}, f"{len(tools)} tools from 3 servers: {sorted(servers)}")
            check(all(len(n) <= 64 for n in names), "all names <= 64 chars")
            res = await s.call_tool("fs__read_text_file", {"path": str(d / "work" / "hello.txt")})
            check(not res.is_error and "hello from soro" in res.content[0].text, "fs read through proxy")
            args = {"entities": [{"name": "soro", "entityType": "project", "observations": ["week 2"]}]}
            r1 = await s.call_tool("memory__create_entities", args)
            check(not r1.is_error, "memory create_entities runs")
            r2 = await s.call_tool("memory__create_entities", args)
            check(r2.is_error and "duplicate mutation blocked" in r2.content[0].text, "identical create_entities blocked by guard")
            e = await s.call_tool("everything__echo", {"message": "ping"})
            check(not e.is_error and "ping" in e.content[0].text, "everything echo")
            try:
                await s.call_tool("nope__nothing", {})
                check(False, "unknown tool should be a protocol error")
            except Exception as exc:
                check("unknown tool" in str(exc), "unknown tool -> JSON-RPC error")
            again = await s.call_tool("everything__echo", {"message": "still here"})
            check(not again.is_error, "session survives the error")
    # Mode B: same servers, two fixed meta-tools
    (d / "find.toml").write_text((d / "soro.toml").read_text() + '\n[proxy]\nmode = "find"\n'
                                 + f'[trace]\nwal = {json.dumps(str(d / "wal_find.jsonl"))}\n')
    params = StdioServerParameters(command=SORO, args=["-c", str(d / "find.toml"), "proxy"])
    async with stdio_client(params) as (r, w):
        async with ClientSession(r, w) as s:
            await s.initialize()
            names = sorted(t.name for t in (await s.list_tools()).tools)
            check(names == ["soro_call", "soro_find_tools"], "find mode lists exactly 2 tools")
            found = await s.call_tool("soro_find_tools", {"query": "read the text contents of a file", "limit": 5})
            hits = [h["name"] for h in json.loads(found.content[0].text)]
            check("fs__read_text_file" in hits, f"soro_find_tools returns fs__read_text_file: {hits}")
            res = await s.call_tool("soro_call", {"name": "fs__read_text_file", "arguments": {"path": str(d / "work" / "hello.txt")}})
            check(not res.is_error and "hello from soro" in res.content[0].text, "soro_call runs the tool")
            args = {"name": "memory__create_entities", "arguments": {"entities": [{"name": "modeb", "entityType": "t", "observations": ["x"]}]}}
            await s.call_tool("soro_call", args)
            dup = await s.call_tool("soro_call", args)
            check(dup.is_error and "duplicate mutation blocked" in dup.content[0].text, "guard applies through soro_call")
            bad = await s.call_tool("soro_call", {"name": "fs__nope", "arguments": {}})
            check(bad.is_error and "soro_find_tools" in bad.content[0].text, "unknown inner tool -> in-band hint")
    print("ALL PASS" if ok else "SOME FAILED")
    print("config dir:", d)

asyncio.run(main())
sys.exit(0 if ok else 1)
