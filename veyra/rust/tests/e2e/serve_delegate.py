"""`soro serve --http` and `soro delegate --mcp` end to end (fake MCP server + scripted fake model).
  python tests/e2e/serve_delegate.py <abs path to soro binary>
"""
import json, os, pathlib, socket, subprocess, sys, tempfile, threading, time, urllib.error, urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SORO, HERE = sys.argv[1], pathlib.Path(__file__).parent.resolve()
ok = True


def check(c, what):
    global ok
    ok &= bool(c)
    print(("PASS " if c else "FAIL ") + what, flush=True)


def tc(name, args, i=0):
    return {"id": f"call_{i}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}


class Model(BaseHTTPRequestHandler):
    """Refund flow: look up the order, refund it, report."""
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        tools_done = [m for m in body["messages"] if m["role"] == "tool"]
        msg = {"role": "assistant", "content": ""}
        if not tools_done:
            msg["tool_calls"] = [tc("shop__get_order", {"order": "o1"})]
        elif len(tools_done) == 1:
            msg["tool_calls"] = [tc("shop__refund", {"order": "o1"}, 1)]
        else:
            msg["content"] = "result: " + tools_done[-1]["content"][:60]
        data = json.dumps({"choices": [{"message": msg}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


msrv = ThreadingHTTPServer(("127.0.0.1", 0), Model)
threading.Thread(target=msrv.serve_forever, daemon=True).start()


def setup():
    d = pathlib.Path(tempfile.mkdtemp(prefix="soro-serve-"))
    (d / "soro.toml").write_text(f'''[[server]]
name = "shop"
command = {json.dumps(sys.executable)}
args = [{json.dumps(str(HERE / "fake_server.py"))}]

[[policy.rule]]
tool = "shop__refund"
action = "deny"
arg_patterns = ["vip"]
reason = "VIP refunds need a human"

[run]
max_steps = 6
[run.model]
base_url = "http://127.0.0.1:{msrv.server_address[1]}/v1"
model = "scripted"
''')
    return d


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def http(port, method, path, body=None, token=None):
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", method=method,
                                 data=None if body is None else json.dumps(body).encode(),
                                 headers={"Content-Type": "application/json", **({"Authorization": f"Bearer {token}"} if token else {})})
    try:
        with urllib.request.urlopen(req, timeout=120) as r:
            return r.status, json.loads(r.read())
    except urllib.error.HTTPError as e:
        return e.code, json.loads(e.read())


def start_serve(d, *extra, env=None):
    port = free_port()
    p = subprocess.Popen([SORO, "-c", str(d / "soro.toml"), "serve", "--http", f"127.0.0.1:{port}", *extra],
                         stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env={**os.environ, **(env or {})})
    for _ in range(300):
        try:
            if http(port, "GET", "/health", token=(env or {}).get("SORO_HTTP_TOKEN"))[0] in (200, 401):
                return p, port
        except Exception:
            time.sleep(0.1)
    p.kill()
    raise SystemExit("soro serve did not start: " + p.stderr.read().decode()[-500:])


# ---- HTTP: health, gate, route, chat (plan-only by default)
d = setup()
p, port = start_serve(d)
try:
    st, r = http(port, "GET", "/health")
    check(st == 200 and r["tools"] == 2, f"/health ({r})")
    st, r = http(port, "POST", "/gate", {"tool": "shop__get_order", "args": {"order": "o1"}})
    check(r["decision"] == "allow", f"/gate read-only -> allow ({r})")
    st, r = http(port, "POST", "/gate", {"tool": "shop__refund", "args": {"order": "o1"}})
    check(r["decision"] == "ask", f"/gate unannotated write -> ask ({r})")
    st, r = http(port, "POST", "/gate", {"tool": "shop__refund", "args": {"order": "vip-7"}})
    check(r["decision"] == "deny" and "VIP" in r["reason"], f"/gate [policy] deny ({r})")
    st, r = http(port, "POST", "/gate", {"tool": "nope__x", "args": {}})
    check(r["decision"] == "deny", "/gate unknown tool -> deny")
    st, r = http(port, "POST", "/route", {"request": "look up an order"})
    check(st == 200 and r["shortlist"] and "decision" in r, f"/route returns shortlist + decision ({st})")
    st, r = http(port, "POST", "/v1/chat/completions", {"model": "x", "messages": [{"role": "user", "content": "refund order o1"}]})
    check(st == 200 and r["object"] == "chat.completion" and r["soro"]["writes_run"] == []
          and r["soro"]["writes_proposed"] and "proposed" in r["choices"][0]["message"]["content"],
          "chat completions: write proposed, not run, without --yes-for")
    st, r = http(port, "GET", "/nope")
    check(st == 404, "unknown route -> 404")
finally:
    p.kill()

# ---- HTTP with --yes-for and a bearer token
d = setup()
p, port = start_serve(d, "--yes-for", "shop__refund", env={"SORO_HTTP_TOKEN": "t0ken"})
try:
    st, _ = http(port, "GET", "/health")
    check(st == 401, "bearer token required when SORO_HTTP_TOKEN is set")
    st, r = http(port, "POST", "/v1/chat/completions", {"messages": [{"role": "user", "content": "refund order o1"}]}, token="t0ken")
    check(st == 200 and r["soro"]["writes_run"] == ["shop__refund"], f"chat completions with --yes-for runs the write ({r.get('soro')})")
finally:
    p.kill()


# ---- MCP delegate
def mcp_session(d, *extra, calls=()):
    p = subprocess.Popen([SORO, "-c", str(d / "soro.toml"), "delegate", "--mcp", *extra],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    msgs = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}]
    msgs += [{"jsonrpc": "2.0", "id": 10 + i, "method": "tools/call", "params": {"name": "soro_delegate", "arguments": a}}
             for i, a in enumerate(calls)]
    out, _ = p.communicate("\n".join(json.dumps(m) for m in msgs) + "\n", timeout=300)
    return {r["id"]: r for r in map(json.loads, filter(None, out.splitlines()))}


d = setup()
r = mcp_session(d, calls=[{"task": "refund order o1"}, {"task": "refund order o1", "allow_writes": ["shop__refund"]}])
check(r[1]["result"]["serverInfo"]["name"] == "soro-delegate", "delegate: initialize")
check([t["name"] for t in r[2]["result"]["tools"]] == ["soro_delegate"], "delegate: one tool, soro_delegate")
check("proposed" in r[10]["result"]["content"][0]["text"], "delegate: write proposed when server allows none")
check("writes run" not in r[11]["result"]["content"][0]["text"], "delegate: caller cannot widen writes beyond the server's --yes-for")

d = setup()
r = mcp_session(d, "--yes-for", "shop__refund", calls=[{"task": "refund order o1"}])
check("writes run: [\"shop__refund\"]" in r[10]["result"]["content"][0]["text"], "delegate: server --yes-for lets the write run")

print("ALL PASS" if ok else "SOME FAILED")
sys.exit(0 if ok else 1)
