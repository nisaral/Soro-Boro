//! A stdio MCP server we spawn and talk to as a client.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex};

use soro_core::config::ServerConfig;
use soro_core::ToolCard;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

pub struct Upstream {
    pub name: String,
    stdin: Mutex<ChildStdin>,
    pending: Pending,
    next_id: AtomicU64,
    _child: Child,
    pub server_info: Value,
    alive: Arc<AtomicBool>,
}

impl Upstream {
    /// Spawn the server, run the MCP handshake, and return a ready client.
    pub async fn spawn(cfg: &ServerConfig, timeout: Duration) -> Result<Self> {
        let mut cmd = Command::new(&cfg.command);
        let file_env = match &cfg.env_file {
            Some(path) => parse_env_file(path)?,
            None => Vec::new(),
        };
        cmd.args(&cfg.args)
            .envs(file_env)
            .envs(&cfg.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit()) // upstream logs go to our stderr, never into the protocol stream
            .kill_on_drop(true);
        let mut child = cmd.spawn().with_context(|| format!("starting server {:?} ({})", cfg.name, cfg.command))?;
        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let p = pending.clone();
        let name = cfg.name.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_r = alive.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    eprintln!("soro: [{name}] ignoring non-JSON line from upstream");
                    continue;
                };
                // Responses carry a numeric id we issued. Server->client requests and notifications are
                // ignored in v0.3 (we advertise no client capabilities, so servers should not send them).
                if msg.get("method").is_none() {
                    if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                        if let Some(tx) = p.lock().await.remove(&id) {
                            let _ = tx.send(msg);
                        }
                    }
                }
            }
            // Upstream exited: fail everything still waiting.
            alive_r.store(false, Ordering::SeqCst);
            p.lock().await.clear();
        });

        let mut up = Self {
            name: cfg.name.clone(),
            stdin: Mutex::new(stdin),
            pending,
            next_id: AtomicU64::new(1),
            _child: child,
            server_info: Value::Null,
            alive,
        };
        let init = up
            .request(
                "initialize",
                json!({
                    "protocolVersion": crate::PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "soro", "version": env!("CARGO_PKG_VERSION")}
                }),
                timeout,
            )
            .await
            .with_context(|| format!("initialize {:?}", cfg.name))?;
        up.server_info = init;
        up.notify("notifications/initialized", json!({})).await?;
        Ok(up)
    }

    async fn write(&self, msg: &Value) -> Result<()> {
        let mut s = self.stdin.lock().await;
        s.write_all(format!("{msg}\n").as_bytes()).await?;
        s.flush().await?;
        Ok(())
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write(&json!({"jsonrpc":"2.0","method":method,"params":params})).await
    }

    /// Send a request and return its `result`, or an error carrying the JSON-RPC error object.
    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        self.write(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})).await?;
        let resp = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => bail!("server {:?} exited before answering {method}", self.name),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                bail!("server {:?} did not answer {method} within {:?}", self.name, timeout)
            }
        };
        if let Some(err) = resp.get("error") {
            return Err(RpcError(err.clone()).into());
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// False once the server's stdout closed (process exited or crashed).
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    /// Capabilities the server declared in `initialize`.
    pub fn has_capability(&self, cap: &str) -> bool {
        self.server_info.pointer(&format!("/capabilities/{cap}")).is_some_and(|v| !v.is_null())
    }

    /// Any paginated list method (`resources/list`, `prompts/list`, ...): concatenates `key` arrays.
    pub async fn list_paged(&self, method: &str, key: &str, timeout: Duration) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..100 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let res = self.request(method, params, timeout).await?;
            out.extend(res.get(key).and_then(Value::as_array).into_iter().flatten().cloned());
            cursor = res.get("nextCursor").and_then(Value::as_str).map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    /// All tools, following `nextCursor` pagination.
    pub async fn list_tools(&self, timeout: Duration) -> Result<Vec<ToolCard>> {
        Ok(self.list_tools_raw(timeout).await?.iter().filter_map(|t| ToolCard::from_mcp(&self.name, t)).collect())
    }

    /// Raw `tools/list` entries, unmodified, following pagination.
    pub async fn list_tools_raw(&self, timeout: Duration) -> Result<Vec<Value>> {
        self.list_paged("tools/list", "tools", timeout).await
    }
}

/// A JSON-RPC error returned by an upstream, passed back to the agent unchanged.
#[derive(Debug)]
pub struct RpcError(pub Value);
impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "upstream error: {}", self.0)
    }
}
impl std::error::Error for RpcError {}

fn parse_env_file(path: &std::path::Path) -> Result<Vec<(String, String)>> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading env_file {}", path.display()))?;
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut s = line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if let Some(rest) = s.strip_prefix("export ") {
            s = rest.trim();
        }
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        let key = k.trim().to_string();
        let val_trimmed = v.trim();
        let val = if val_trimmed.starts_with('"') && val_trimmed.ends_with('"') && val_trimmed.len() >= 2 {
            serde_json::from_str::<String>(val_trimmed).unwrap_or_else(|_| val_trimmed[1..val_trimmed.len() - 1].to_string())
        } else if val_trimmed.starts_with('\'') && val_trimmed.ends_with('\'') && val_trimmed.len() >= 2 {
            val_trimmed[1..val_trimmed.len() - 1].to_string()
        } else {
            val_trimmed.to_string()
        };
        out.push((key, val));
    }
    Ok(out)
}
