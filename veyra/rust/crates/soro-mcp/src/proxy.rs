//! The aggregating proxy: one MCP server on our stdio, N upstream servers behind it.
//!
//! Mode A (static session profile): the tool list is built once at startup and never reordered or
//! shrunk mid-session, so the agent's prompt cache stays valid. Every `tools/call` goes through:
//! lock check -> guard -> WAL intent -> upstream -> WAL outcome -> guard finish -> trace.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

use soro_core::config::{Config, OnMismatch, ProxyMode};
use soro_route::router::{router_config, RouteTool, Router};
use soro_core::trace::Trace;
use soro_core::wal::{self, now_ms, ResultPolicy, Wal};
use soro_core::{Guard, GuardDecision, LockCheck, LockFile, SideEffect, ToolCard};

use crate::upstream::{RpcError, Upstream};
use crate::{namespaced, PROTOCOL_VERSION};

#[derive(Debug, Clone)]
pub struct ExposedTool {
    pub card: ToolCard,
    pub effect: SideEffect,
    /// Why the tool is hidden and blocked, if it is.
    pub blocked: Option<String>,
}

pub struct ProxyState {
    pub upstreams: BTreeMap<String, Arc<Upstream>>,
    pub tools: BTreeMap<String, ExposedTool>,
    guard: Mutex<Guard>,
    wal: Mutex<Wal>,
    trace: Trace,
    call_timeout: Duration,
    wal_results: ResultPolicy,
    mode: ProxyMode,
    policy: soro_core::PolicyConfig,
    /// Mode B search over visible tools (MiniLM if available, else BM25).
    router: Option<Router>,
}

pub const FIND_TOOL: &str = "soro_find_tools";
pub const CALL_TOOL: &str = "soro_call";

/// Start every upstream, list tools, apply soro.lock, replay the WAL into the guard.
pub async fn build_state(cfg: &Config, startup_timeout: Duration, call_timeout: Duration) -> Result<ProxyState> {
    let trace = Trace::open(&cfg.trace.path)?;
    let lock = LockFile::load(&cfg.lock.path)?;
    if lock.is_none() {
        eprintln!(
            "soro: no {} yet; tools are not pinned. Run `soro lock` after checking the tool list.",
            cfg.lock.path.display()
        );
    }

    let mut upstreams = BTreeMap::new();
    let mut tools = BTreeMap::new();
    for s in &cfg.servers {
        let up = match Upstream::spawn(s, startup_timeout).await {
            Ok(u) => Arc::new(u),
            Err(e) => {
                eprintln!("soro: server {:?} failed to start, skipping it: {e:#}", s.name);
                trace.event("upstream_failed", json!({"server": s.name, "error": format!("{e:#}")}));
                continue;
            }
        };
        let cards = match up.list_tools(startup_timeout).await {
            Ok(c) => c,
            Err(e) => {
                eprintln!("soro: server {:?} tools/list failed, skipping it: {e:#}", s.name);
                continue;
            }
        };
        if let Some(lf) = &lock {
            for gone in lf.removed(&s.name, &cards) {
                eprintln!("soro: [{}] pinned tool `{gone}` is no longer offered", s.name);
            }
        }
        for card in cards {
            let check = lock.as_ref().map(|l| l.check(&card)).unwrap_or(LockCheck::New);
            let blocked = match &check {
                LockCheck::Ok => None,
                LockCheck::New if lock.is_none() => None,
                LockCheck::New => {
                    eprintln!("soro: [{}] new tool `{}` is not in soro.lock", s.name, card.name);
                    (cfg.lock.on_new == OnMismatch::Block).then(|| "not pinned in soro.lock".to_string())
                }
                LockCheck::Changed { diff } => {
                    eprintln!("soro: [{}] tool `{}` changed since it was pinned:\n{diff}", s.name, card.name);
                    (cfg.lock.on_change == OnMismatch::Block)
                        .then(|| "definition changed since it was pinned in soro.lock".to_string())
                }
            };
            trace.event(
                "tool_loaded",
                json!({"server": s.name, "tool": card.name, "lock": format!("{check:?}"), "blocked": blocked}),
            );
            let effect = SideEffect::of(&card);
            let exposed = namespaced(&s.name, &card.name);
            if let Some(prev) = tools.get(&exposed) {
                let prev: &ExposedTool = prev;
                anyhow::bail!(
                    "tool name collision: {}/{} and {}/{} both map to `{exposed}`; rename a server in soro.toml",
                    prev.card.server, prev.card.name, s.name, card.name
                );
            }
            tools.insert(exposed, ExposedTool { card, effect, blocked });
        }
        upstreams.insert(s.name.clone(), up);
    }

    // Replay recent successful mutations so a retry after a restart is still caught.
    let mut guard = Guard::new(cfg.guard.clone());
    let now = Instant::now();
    let now_wall = now_ms();
    let recs = wal::read_all(&cfg.trace.wal).unwrap_or_default();
    for r in recs.iter().filter(|r| r.kind == "outcome" && r.status.as_deref() == Some("success")) {
        let age = Duration::from_millis(now_wall.saturating_sub(r.ts_ms));
        guard.restore_done(r.key.clone(), r.result.clone().unwrap_or(Value::Null), age, now);
    }
    for o in wal::orphaned_intents(&recs) {
        eprintln!(
            "soro: WAL has an unfinished call to {}__{} (seq {}): it may or may not have run before the last exit",
            o.server, o.tool, o.seq
        );
    }

    let tools_for_index: Vec<RouteTool> = tools
        .iter()
        .filter(|(_, t)| t.blocked.is_none())
        .map(|(n, t)| RouteTool { name: n.clone(), card: t.card.clone(), effect: t.effect })
        .collect();
    Ok(ProxyState {
        upstreams,
        tools,
        guard: Mutex::new(guard),
        wal: Mutex::new(Wal::open(&cfg.trace.wal)?),
        trace,
        call_timeout,
        wal_results: cfg.trace.wal_results,
        mode: cfg.proxy.mode,
        policy: cfg.policy.clone(),
        router: if cfg.proxy.mode == ProxyMode::Find { Some(build_router(cfg, tools_for_index)?) } else { None },
    })
}

fn build_router(cfg: &Config, tools: Vec<RouteTool>) -> Result<Router> {
    Ok(Router::new(router_config(cfg.router.as_ref())?, tools))
}

fn meta_tools() -> Value {
    json!({ "tools": [
        {
            "name": FIND_TOOL,
            "description": "Search the tools available through soro (many MCP servers) and get the best matches with \
                            their input schemas. Call this first, then call one of the returned tools with soro_call.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string", "description": "What you want to do, in plain words"},
                "limit": {"type": "integer", "description": "How many tools to return (default 5, max 20)"}
            }, "required": ["query"]},
            "annotations": {"readOnlyHint": true}
        },
        {
            "name": CALL_TOOL,
            "description": "Call a tool returned by soro_find_tools. Duplicate side-effecting calls are blocked by \
                            soro's guard; read its message instead of retrying.",
            "inputSchema": {"type": "object", "properties": {
                "name": {"type": "string", "description": "Exact tool name from soro_find_tools"},
                "arguments": {"type": "object", "description": "Arguments matching that tool's inputSchema"}
            }, "required": ["name"]}
        }
    ]})
}

impl ProxyState {
    /// In-process tool call for direct callers: enforces `[policy]` including fail-closed `Ask`.
    pub async fn call(&self, name: &str, arguments: Value) -> std::result::Result<Value, (i64, String)> {
        self.call_tool_inner(&json!({"name": name, "arguments": arguments}), false).await
    }

    /// In-process tool call for embedded harnesses (`soro run`) after interactive/flag confirmation.
    pub async fn call_with_approval(
        &self,
        name: &str,
        arguments: Value,
        policy_ask_approved: bool,
    ) -> std::result::Result<Value, (i64, String)> {
        self.call_tool_inner(&json!({"name": name, "arguments": arguments}), policy_ask_approved).await
    }

    /// Visible (not lock-blocked) tools, for building a router.
    pub fn route_tools(&self) -> Vec<RouteTool> {
        self.tools
            .iter()
            .filter(|(_, t)| t.blocked.is_none())
            .map(|(n, t)| RouteTool { name: n.clone(), card: t.card.clone(), effect: t.effect })
            .collect()
    }

    pub fn trace_event(&self, kind: &str, fields: Value) {
        self.trace.event(kind, fields);
    }

    /// Active `[policy]` configuration for callers sharing this gateway (e.g. `soro run`).
    pub fn policy(&self) -> &soro_core::PolicyConfig {
        &self.policy
    }

    fn find_tools(&self, args: &Value) -> Value {
        let query = args.get("query").and_then(Value::as_str).unwrap_or_default();
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(5).clamp(1, 20) as usize;
        let Some(router) = &self.router else { return tool_error("soro: find mode is not enabled".into()) };
        let (stage, cands) = router.candidates(query, limit);
        let hits: Vec<Value> = cands
            .iter()
            .map(|c| {
                let t = &self.tools[&c.name];
                json!({"name": c.name, "server": t.card.server, "description": t.card.description,
                       "inputSchema": t.card.input_schema, "side_effect": t.effect})
            })
            .collect();
        self.trace.event("find_tools", json!({"query": query, "stage": stage,
            "returned": hits.iter().map(|h| h["name"].clone()).collect::<Vec<_>>()}));
        json!({"content": [{"type": "text", "text": serde_json::to_string_pretty(&hits).unwrap_or_default()}],
               "structuredContent": {"tools": hits}})
    }

    fn tools_list(&self) -> Value {
        if self.mode == ProxyMode::Find {
            return meta_tools();
        }
        let tools: Vec<Value> = self
            .tools
            .iter()
            .filter(|(_, t)| t.blocked.is_none())
            .map(|(name, t)| {
                let mut v = json!({
                    "name": name,
                    "description": format!("[{}] {}", t.card.server, t.card.description),
                    "inputSchema": if t.card.input_schema.is_null() { json!({"type":"object"}) } else { t.card.input_schema.clone() },
                });
                if !t.card.annotations.is_null() {
                    v["annotations"] = t.card.annotations.clone();
                }
                v
            })
            .collect();
        json!({ "tools": tools })
    }

    async fn call_tool(&self, params: &Value) -> std::result::Result<Value, (i64, String)> {
        self.call_tool_inner(params, false).await
    }

    async fn call_tool_inner(&self, params: &Value, policy_ask_approved: bool) -> std::result::Result<Value, (i64, String)> {
        let name = params.get("name").and_then(Value::as_str).ok_or((-32602, "missing tool name".to_string()))?;
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let Some(tool) = self.tools.get(name) else {
            return Err((-32602, format!("unknown tool: {name}")));
        };
        let (server, upstream_tool) = (tool.card.server.as_str(), tool.card.name.as_str());
        if let Some(why) = &tool.blocked {
            self.trace.event("call_blocked", json!({"tool": name, "reason": "lock", "detail": why}));
            return Ok(tool_error(format!("soro: `{name}` is blocked: {why}. Ask the user to review it with `soro lock --diff`.")));
        }

        match self.policy.evaluate(Some(server), name, &args, None) {
            soro_core::PolicyDecision::Deny { rule_index, reason } => {
                self.trace.event(
                    "call_blocked",
                    json!({"tool": name, "reason": "policy", "rule_index": rule_index, "detail": reason}),
                );
                return Ok(tool_error(format!("soro: `{name}` denied by [policy]: {reason}")));
            }
            soro_core::PolicyDecision::Ask { rule_index, reason } if !policy_ask_approved => {
                self.trace.event(
                    "call_blocked",
                    json!({"tool": name, "reason": "policy_ask", "rule_index": rule_index, "detail": reason}),
                );
                return Ok(tool_error(format!(
                    "soro: `{name}` requires interactive confirmation under [policy] ({reason}), \
                     which is unavailable in `soro proxy`. Use `soro run` or update `[policy]` in soro.toml."
                )));
            }
            _ => {}
        }

        let key = Guard::call_key(server, upstream_tool, &args);
        let decision = self.guard.lock().await.check(&key, tool.effect, Instant::now());
        if decision != GuardDecision::Allow {
            self.trace.event("call_blocked", json!({"tool": name, "effect": tool.effect, "guard": decision}));
            let mut msg = decision.agent_message(name).unwrap_or_default();
            let mut out = tool_error(String::new());
            if let GuardDecision::PreventDuplicate { previous, seconds_ago, at_ms } = &decision {
                if previous.get("soro_redacted").is_some() || previous.is_null() {
                    msg.push_str(
                        "\n\nThe earlier result is not available (the proxy restarted and wal_results is not \
                         \"full\"); the earlier call did succeed.",
                    );
                } else {
                    msg.push_str(&format!("\n\n--- cached result (not a fresh execution) ---\n{previous}"));
                }
                out["_meta"] = json!({"soro/guard": {"replay": true, "decision": "prevent_duplicate",
                    "original_at": wal::iso8601(*at_ms), "seconds_ago": seconds_ago}});
            }
            out["content"][0]["text"] = json!(msg);
            return Ok(out);
        }

        let mutating = tool.effect != SideEffect::Read;
        if mutating {
            let _ = self.wal.lock().await.append("intent", &key, server, upstream_tool, None, None);
        }
        let started = Instant::now();
        let up = &self.upstreams[server];
        let res = up
            .request("tools/call", json!({"name": upstream_tool, "arguments": args}), self.call_timeout)
            .await;
        let ms = started.elapsed().as_millis() as u64;

        let (out, success) = match res {
            Ok(r) => {
                let ok = r.get("isError").and_then(Value::as_bool) != Some(true);
                (Ok(r), ok)
            }
            Err(e) => {
                let msg = match e.downcast_ref::<RpcError>() {
                    Some(RpcError(obj)) => obj.get("message").and_then(Value::as_str).unwrap_or("error").to_string(),
                    None => format!("{e:#}"),
                };
                (Ok(tool_error(format!("soro: upstream `{server}` failed: {msg}"))), false)
            }
        };
        let result_v = out.as_ref().map(Clone::clone).unwrap_or(Value::Null);
        if mutating {
            let status = if success { "success" } else { "error" };
            let stored = self.wal_results.apply(&result_v);
            let _ = self.wal.lock().await.append("outcome", &key, server, upstream_tool, Some(status), stored);
        }
        self.guard.lock().await.finish(&key, tool.effect, success, &result_v, Instant::now());
        self.trace.event("call", json!({"tool": name, "effect": tool.effect, "success": success, "ms": ms}));
        out
    }

    /// Handle one JSON-RPC message from the agent. Returns the response, or None for notifications.
    pub async fn handle(&self, msg: Value) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or_default();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let id = id?; // notifications (initialized, cancelled, ...) need no answer in v0.3

        let result: std::result::Result<Value, (i64, String)> = match method {
            "initialize" => Ok(json!({
                "protocolVersion": params.get("protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL_VERSION),
                // listChanged=false: Mode A never changes the list mid-session (prompt-cache safety).
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "soro", "version": env!("CARGO_PKG_VERSION")},
                "instructions": "Tools from several MCP servers, named <server>__<tool>. Soro blocks duplicate \
                                 side-effecting calls and repeated identical reads; when it does, read its message \
                                 instead of retrying."
            })),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(self.tools_list()),
            "tools/call" if self.mode == ProxyMode::Find => {
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                match params.get("name").and_then(Value::as_str) {
                    Some(FIND_TOOL) => Ok(self.find_tools(&args)),
                    Some(CALL_TOOL) => {
                        let inner = json!({"name": args.get("name").cloned().unwrap_or(Value::Null),
                                           "arguments": args.get("arguments").cloned().unwrap_or_else(|| json!({}))});
                        match self.call_tool(&inner).await {
                            // Unknown inner tool: tell the agent in-band so it can search again.
                            Err((_, m)) => Ok(tool_error(format!("soro: {m}. Use soro_find_tools to get exact names."))),
                            ok => ok,
                        }
                    }
                    Some(other) => Err((-32602, format!("unknown tool: {other} (find mode exposes {FIND_TOOL} and {CALL_TOOL})"))),
                    None => Err((-32602, "missing tool name".into())),
                }
            }
            "tools/call" => self.call_tool(&params).await,
            "resources/list" => Ok(json!({"resources": []})),
            "prompts/list" => Ok(json!({"prompts": []})),
            other => Err((-32601, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc":"2.0","id":id,"result":r}),
            Err((code, message)) => json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}),
        })
    }
}

fn tool_error(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// Serve MCP on stdin/stdout until stdin closes. Requests are handled concurrently.
pub async fn serve_stdio(state: Arc<ProxyState>) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(v) = rx.recv().await {
            if out.write_all(format!("{v}\n").as_bytes()).await.is_err() {
                break;
            }
            let _ = out.flush().await;
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}));
                continue;
            }
        };
        let st = state.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Some(resp) = st.handle(msg).await {
                let _ = tx.send(resp);
            }
        });
    }
    drop(tx);
    let _ = writer.await;
    Ok(())
}
