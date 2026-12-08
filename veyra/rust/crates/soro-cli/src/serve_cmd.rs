//! Interfaces on top of the gateway and harness (feature `agent`):
//!
//! - `soro serve --http <addr>`: a small local HTTP API.
//!     GET  /health
//!     POST /route                {"request": "..."}                 -> shortlist, pick, decision
//!     POST /gate                 {"tool": "srv__tool", "args": {}}   -> allow | ask | deny (+ reason)
//!     POST /v1/chat/completions  OpenAI-compatible: the last user message is run as a `soro run` task
//!   Binds to 127.0.0.1 by default. If `SORO_HTTP_TOKEN` is set, every request needs
//!   `Authorization: Bearer <token>`. Writes run only for tools passed with `--yes-for`; everything
//!   else is plan-only (proposed, not executed).
//! - `soro delegate --mcp`: an MCP stdio server with one tool, `soro_delegate(task)`, so a host agent
//!   (Claude Code, Cursor, ...) can hand a sub-task to the `[run.model]` under soro's gate. The caller
//!   can never widen write permission beyond the server's own `--yes-for` list.
//!
//! Hand-rolled HTTP/1.1 (one request per connection) to avoid new dependencies.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use soro_core::guard::SideEffect;
use soro_core::policy::PolicyDecision;
use soro_core::Config;
use soro_mcp::proxy::ProxyState;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

struct Ctx {
    cfg: Config,
    state: Arc<ProxyState>,
    router: Arc<std::sync::Mutex<soro_route::router::Router>>,
    run_cfg: soro_run::RunConfig,
    yes_for: Vec<String>,
    runs_dir: PathBuf,
    token: Option<String>,
}

/// Gate decision for one proposed call, without running it.
pub fn gate_decision(cfg: &Config, state: &ProxyState, tool: &str, args: &Value) -> Value {
    let Some(t) = state.tools.get(tool) else {
        return json!({"decision": "deny", "reason": format!("unknown tool `{tool}`")});
    };
    if let Some(why) = &t.blocked {
        return json!({"decision": "deny", "reason": why, "effect": format!("{:?}", t.effect)});
    }
    let effect = format!("{:?}", t.effect);
    match cfg.policy.evaluate(None, tool, args, None) {
        PolicyDecision::Deny { reason, .. } => json!({"decision": "deny", "reason": reason, "effect": effect}),
        PolicyDecision::Ask { reason, .. } => json!({"decision": "ask", "reason": reason, "effect": effect}),
        PolicyDecision::Allow { reason, .. } => json!({"decision": "allow", "reason": reason, "effect": effect}),
        PolicyDecision::Default => {
            if t.effect == SideEffect::Read {
                json!({"decision": "allow", "reason": "read-only tool", "effect": effect})
            } else {
                json!({"decision": "ask", "reason": "tool can change state (or has no annotations); needs confirmation", "effect": effect})
            }
        }
    }
}

async fn build_ctx(cfg: Config, yes_for: Vec<String>) -> Result<Ctx> {
    let state = soro_mcp::proxy::build_state(&cfg, std::time::Duration::from_secs(30), std::time::Duration::from_secs(300)).await?;
    if !cfg.servers.is_empty() && state.tools.is_empty() {
        bail!("all configured MCP servers failed to start or returned 0 tools");
    }
    let rcfg = soro_route::router::router_config(cfg.router.as_ref())?;
    let router = soro_route::router::Router::new(rcfg, state.route_tools());
    let run_cfg = soro_run::run_config(cfg.run.as_ref())?;
    let runs_dir = cfg.trace.wal.parent().map(|p| p.join("runs")).unwrap_or_else(|| PathBuf::from(".soro/runs"));
    let token = std::env::var("SORO_HTTP_TOKEN").ok().filter(|t| !t.is_empty());
    Ok(Ctx { cfg, state: Arc::new(state), router: Arc::new(std::sync::Mutex::new(router)), run_cfg, yes_for, runs_dir, token })
}

async fn run_delegated(ctx: &Ctx, task: &str, allow: &[String]) -> Result<soro_run::RunReport> {
    // The caller may narrow write permission, never widen it beyond the server's --yes-for.
    let yes_for: Vec<String> = if allow.is_empty() {
        ctx.yes_for.clone()
    } else {
        allow.iter().filter(|t| ctx.yes_for.contains(t)).cloned().collect()
    };
    let approval = soro_run::Approval { yes_all: false, plan_only: yes_for.is_empty(), yes_for, interactive: false };
    soro_run::run_task_with_options(
        ctx.state.clone(),
        ctx.cfg.router.as_ref(),
        ctx.run_cfg.clone(),
        approval,
        task,
        &ctx.runs_dir,
        None,
        false,
    )
    .await
}

fn report_text(rep: &soro_run::RunReport) -> (String, bool) {
    let (head, ok) = match &rep.outcome {
        soro_run::Outcome::Done { answer } => (answer.clone(), true),
        other => (format!("soro run stopped: {}", serde_json::to_string(other).unwrap_or_default()), false),
    };
    let mut s = head;
    if !rep.writes_run.is_empty() {
        s.push_str(&format!("\n\nwrites run: {:?}", rep.writes_run));
    }
    if !rep.writes_proposed.is_empty() {
        s.push_str(&format!("\n\nwrites proposed (not run, need approval): {}", Value::Array(rep.writes_proposed.clone())));
    }
    if !rep.writes_declined.is_empty() {
        s.push_str(&format!("\n\nwrites declined: {:?}", rep.writes_declined));
    }
    (s, ok)
}

// ----------------------------------------------------------------------------------------- HTTP

pub async fn serve_http(cfg: Config, addr: &str, yes_for: Vec<String>) -> Result<()> {
    let ctx = Arc::new(build_ctx(cfg, yes_for).await?);
    let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("binding {addr}"))?;
    eprintln!(
        "soro serve: http://{} ({} tools; auth {}; writes allowed for {:?})",
        listener.local_addr()?,
        ctx.state.tools.len(),
        if ctx.token.is_some() { "bearer token" } else { "none (localhost only recommended)" },
        ctx.yes_for
    );
    loop {
        let (sock, _) = listener.accept().await?;
        let ctx = ctx.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(ctx, sock).await {
                eprintln!("soro serve: connection error: {e:#}");
            }
        });
    }
}

async fn handle_conn(ctx: Arc<Ctx>, sock: tokio::net::TcpStream) -> Result<()> {
    let mut reader = BufReader::new(sock);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
    let mut content_length = 0usize;
    let mut auth: Option<String> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => content_length = v.trim().parse().unwrap_or(0),
                "authorization" => auth = Some(v.trim().to_string()),
                _ => {}
            }
        }
    }
    if content_length > 8 * 1024 * 1024 {
        return respond(reader.get_mut(), 413, &json!({"error": "body too large"})).await;
    }
    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body).await?;
    let sock = reader.get_mut();

    if let Some(tok) = &ctx.token {
        if auth.as_deref() != Some(&format!("Bearer {tok}")) {
            return respond(sock, 401, &json!({"error": "missing or wrong bearer token"})).await;
        }
    }
    let input: Value = if body.is_empty() { json!({}) } else { serde_json::from_slice(&body).unwrap_or(Value::Null) };
    if method == "POST" && input.is_null() {
        return respond(sock, 400, &json!({"error": "body must be JSON"})).await;
    }

    let (status, out) = match (method.as_str(), path.as_str()) {
        ("GET", "/health") => (200, json!({"ok": true, "tools": ctx.state.tools.len()})),
        ("POST", "/route") => match input.get("request").and_then(Value::as_str) {
            Some(req) => {
                let (router, req) = (ctx.router.clone(), req.to_string());
                match tokio::task::spawn_blocking(move || router.lock().map_err(|_| anyhow::anyhow!("router poisoned"))?.route(&req)).await? {
                    Ok(r) => (200, serde_json::to_value(r)?),
                    Err(e) => (500, json!({"error": format!("{e:#}")})),
                }
            }
            None => (400, json!({"error": "need {\"request\": \"...\"}"})),
        },
        ("POST", "/gate") => match input.get("tool").and_then(Value::as_str) {
            Some(tool) => (200, gate_decision(&ctx.cfg, &ctx.state, tool, input.get("args").unwrap_or(&json!({})))),
            None => (400, json!({"error": "need {\"tool\": \"server__tool\", \"args\": {...}}"})),
        },
        ("POST", "/v1/chat/completions") => {
            let task = input["messages"]
                .as_array()
                .and_then(|m| m.iter().rev().find(|x| x["role"] == "user"))
                .and_then(|m| m["content"].as_str())
                .unwrap_or_default()
                .to_string();
            if task.trim().is_empty() {
                (400, json!({"error": "no user message"}))
            } else {
                match run_delegated(&ctx, &task, &[]).await {
                    Ok(rep) => {
                        let (text, _) = report_text(&rep);
                        (200, json!({
                            "id": rep.id, "object": "chat.completion", "model": format!("soro/{}", ctx.run_cfg.model.model),
                            "created": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
                            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": text}}],
                            "usage": {"prompt_tokens": rep.prompt_tokens, "completion_tokens": rep.completion_tokens,
                                      "total_tokens": rep.prompt_tokens + rep.completion_tokens},
                            "soro": {"outcome": rep.outcome, "steps": rep.steps, "writes_run": rep.writes_run,
                                     "writes_proposed": rep.writes_proposed, "writes_declined": rep.writes_declined}
                        }))
                    }
                    Err(e) => (500, json!({"error": format!("{e:#}")})),
                }
            }
        }
        _ => (404, json!({"error": format!("no route {method} {path}")})),
    };
    respond(sock, status, &out).await
}

async fn respond(sock: &mut tokio::net::TcpStream, status: u16, body: &Value) -> Result<()> {
    let text = serde_json::to_vec(body)?;
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        text.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(&text).await?;
    sock.flush().await?;
    Ok(())
}

// ---------------------------------------------------------------------------------- MCP delegate

pub async fn serve_delegate_mcp(cfg: Config, yes_for: Vec<String>) -> Result<()> {
    let ctx = build_ctx(cfg, yes_for).await?;
    eprintln!("soro delegate: MCP on stdio; writes allowed for {:?} (others are proposed only)", ctx.yes_for);
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut out = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = msg.get("id").cloned() else { continue }; // notifications need no reply
        let method = msg["method"].as_str().unwrap_or_default();
        let reply = match method {
            "initialize" => json!({"jsonrpc": "2.0", "id": id, "result": {
                "protocolVersion": msg["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "soro-delegate", "version": env!("CARGO_PKG_VERSION")}}}),
            "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{
                "name": "soro_delegate",
                "description": format!(
                    "Hand a self-contained sub-task to a separate agent ({}) that works through soro's guarded tools \
                     ({} tools). It returns its answer plus any writes it ran or proposed. Writes run only for tools \
                     the soro server allows; other writes come back as proposals.",
                    ctx.run_cfg.model.model, ctx.state.tools.len()),
                "inputSchema": {"type": "object", "properties": {
                    "task": {"type": "string", "description": "The sub-task, in plain words, with any paths it needs"},
                    "allow_writes": {"type": "array", "items": {"type": "string"},
                        "description": "Optional: narrow which write tools may run (subset of the server's allowed list)"}},
                    "required": ["task"]},
                "annotations": {"readOnlyHint": false, "destructiveHint": false, "openWorldHint": true}}]}}),
            "tools/call" if msg["params"]["name"] == "soro_delegate" => {
                let args = &msg["params"]["arguments"];
                let task = args["task"].as_str().unwrap_or_default();
                let allow: Vec<String> =
                    args["allow_writes"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(String::from)).collect();
                let (text, ok) = match run_delegated(&ctx, task, &allow).await {
                    Ok(rep) => report_text(&rep),
                    Err(e) => (format!("soro delegate failed: {e:#}"), false),
                };
                json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": text}], "isError": !ok}})
            }
            "tools/call" => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "unknown tool"}}),
            _ => json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("method not found: {method}")}}),
        };
        let mut s = serde_json::to_string(&reply)?;
        s.push('\n');
        out.write_all(s.as_bytes()).await?;
        out.flush().await?;
    }
    Ok(())
}
