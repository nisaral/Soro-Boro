//! `soro run` R0: a bounded single-model agent loop.
//!
//! - Any OpenAI-compatible model with tool calling ([`llm::chat`]).
//! - Each step offers only a shortlist of tools for the current sub-goal (MiniLM/BM25 via soro-route),
//!   plus tools already used in this run, instead of the whole catalog.
//! - Every tool call goes through the gateway in-process ([`ProxyState::call`]): soro.lock, guard
//!   (duplicate mutations, no-progress reads, budget), WAL, trace.
//! - Writes pause: a mutating or unannotated tool runs only after confirmation (interactive, `--yes-for`,
//!   `--yes`), or is only proposed in `--plan-only`. Model reasoning is logged, never acted on.
//! - Budgets on steps, tokens and wall time; stuck detection (same call repeated, guard no-progress);
//!   a JSONL run log.

pub mod llm;

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use soro_core::SideEffect;
use soro_mcp::proxy::ProxyState;
use soro_route::engine::LlmConfig;
use soro_route::router::{router_config, Router};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfig {
    #[serde(default = "d_steps")]
    pub max_steps: u32,
    #[serde(default = "d_tokens")]
    pub max_tokens: u64,
    #[serde(default = "d_wall")]
    pub max_wall_s: u64,
    /// Tools offered per step (shortlist size).
    #[serde(default = "d_k")]
    pub tools_per_step: usize,
    /// Characters of a tool result kept in context; older results are cut harder.
    #[serde(default = "d_result_chars")]
    pub max_result_chars: usize,
    pub model: LlmConfig,
    #[serde(default)]
    pub system_prompt: Option<String>,
}
fn d_steps() -> u32 {
    30
}
fn d_tokens() -> u64 {
    200_000
}
fn d_wall() -> u64 {
    900
}
fn d_k() -> usize {
    12
}
fn d_result_chars() -> usize {
    4000
}

/// Parse `[run]` from soro.toml (kept raw in soro-core).
pub fn run_config(raw: Option<&Value>) -> Result<RunConfig> {
    let v = raw.ok_or_else(|| anyhow::anyhow!("no [run] section in soro.toml (needs at least [run.model] base_url and model)"))?;
    Ok(serde_json::from_value(v.clone())?)
}

/// How writes get approved.
#[derive(Debug, Clone, Default)]
pub struct Approval {
    /// Approve every write without asking.
    pub yes_all: bool,
    /// Exposed tool names approved without asking.
    pub yes_for: Vec<String>,
    /// Never run writes; record them as proposed.
    pub plan_only: bool,
    /// Ask on the terminal for anything else (otherwise deny).
    pub interactive: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Done { answer: String },
    Stuck { detail: String },
    Budget { which: String },
    Error { detail: String },
}

#[derive(Debug, Serialize)]
pub struct RunReport {
    pub id: String,
    pub outcome: Outcome,
    pub steps: u32,
    pub tool_calls: u32,
    pub writes_run: Vec<String>,
    pub writes_declined: Vec<String>,
    pub writes_proposed: Vec<Value>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub log: PathBuf,
}

struct RunLog {
    f: std::fs::File,
}
impl RunLog {
    fn open(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        Ok(Self { f: std::fs::OpenOptions::new().create(true).append(true).open(path)? })
    }
    fn ev(&mut self, kind: &str, mut v: Value) {
        if let Value::Object(m) = &mut v {
            m.insert("event".into(), kind.into());
            m.insert("ts_ms".into(), soro_core::wal::now_ms().into());
        }
        let _ = writeln!(self.f, "{v}");
    }
}

const DEFAULT_SYSTEM: &str = "You are an agent that completes the user's task using the tools provided. \
Work step by step: call a tool when you need information or need to act, read its result, then continue. \
Tools that change things may be paused for the user's confirmation; if a call is declined or blocked, do not \
retry it with tweaked arguments: continue without it or explain. When the task is complete, reply with a short \
final answer and no tool calls.";

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}… [{} more chars cut by soro]", s.chars().take(n).collect::<String>(), s.chars().count() - n)
    }
}

/// Text of an MCP CallToolResult for the model.
fn result_text(v: &Value) -> String {
    let parts: Vec<String> = v
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|c| c.get("text").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| c.to_string()))
        .collect();
    if parts.is_empty() {
        v.to_string()
    } else {
        parts.join("\n")
    }
}

pub async fn run_task(
    state: Arc<ProxyState>,
    router_raw: Option<&Value>,
    cfg: RunConfig,
    approval: Approval,
    task: &str,
    runs_dir: &Path,
) -> Result<RunReport> {
    let started = Instant::now();
    let id = format!("run-{}", soro_core::wal::now_ms());
    let log_path = runs_dir.join(format!("{id}.jsonl"));
    let mut log = RunLog::open(&log_path)?;
    let router = Router::new(router_config(router_raw)?, state.route_tools());
    log.ev("start", json!({"id": id, "task": task, "model": cfg.model.model, "tools_in_catalog": router.len()}));

    let mut messages = vec![
        json!({"role": "system", "content": cfg.system_prompt.clone().unwrap_or_else(|| DEFAULT_SYSTEM.to_string())}),
        json!({"role": "user", "content": task}),
    ];
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut rep = RunReport {
        id: id.clone(),
        outcome: Outcome::Error { detail: "not started".into() },
        steps: 0,
        tool_calls: 0,
        writes_run: vec![],
        writes_declined: vec![],
        writes_proposed: vec![],
        prompt_tokens: 0,
        completion_tokens: 0,
        log: log_path.clone(),
    };
    let mut last_sig: Option<String> = None;
    let mut repeats = 0u32;
    let mut nudged = false;
    let mut last_goal = String::new();

    let outcome = 'run: loop {
        if rep.steps >= cfg.max_steps {
            break Outcome::Budget { which: format!("max_steps ({})", cfg.max_steps) };
        }
        if rep.prompt_tokens + rep.completion_tokens >= cfg.max_tokens {
            break Outcome::Budget { which: format!("max_tokens ({})", cfg.max_tokens) };
        }
        if started.elapsed().as_secs() >= cfg.max_wall_s {
            break Outcome::Budget { which: format!("max_wall_s ({})", cfg.max_wall_s) };
        }
        rep.steps += 1;

        // Tools for this step: shortlist for the task + the model's latest stated sub-goal, plus tools already used.
        let query = format!("{task}\n{}", cut(&last_goal, 300));
        let (stage, cands) = router.candidates(&query, cfg.tools_per_step);
        let mut offered: Vec<String> = cands.iter().map(|c| c.name.clone()).collect();
        for u in &used {
            if !offered.contains(u) {
                offered.push(u.clone());
            }
        }
        let tool_defs: Vec<Value> = offered
            .iter()
            .filter_map(|n| router.tool(n))
            .map(|t| {
                let schema = if t.card.input_schema.is_object() { t.card.input_schema.clone() } else { json!({"type": "object"}) };
                json!({"type": "function", "function": {"name": t.name, "description": cut(&t.card.description, 1000), "parameters": schema}})
            })
            .collect();

        // Older tool results are cut harder (simple compaction).
        let n = messages.len();
        let ctx: Vec<Value> = messages
            .iter()
            .enumerate()
            .map(|(i, m)| {
                if m["role"] == "tool" && i + 8 < n {
                    let mut m = m.clone();
                    m["content"] = cut(m["content"].as_str().unwrap_or_default(), 400).into();
                    m
                } else {
                    m.clone()
                }
            })
            .collect();

        log.ev("step", json!({"step": rep.steps, "shortlist_stage": stage, "tools_offered": offered}));
        let mcfg = cfg.model.clone();
        let reply = match tokio::task::spawn_blocking(move || llm::chat(&mcfg, &ctx, &tool_defs)).await? {
            Ok(r) => r,
            Err(e) => break Outcome::Error { detail: format!("model call failed: {e:#}") },
        };
        rep.prompt_tokens += reply.prompt_tokens;
        rep.completion_tokens += reply.completion_tokens;
        if !reply.reasoning.is_empty() {
            log.ev("reasoning", json!({"step": rep.steps, "text": reply.reasoning}));
        }
        log.ev("assistant", json!({"step": rep.steps, "content": reply.content,
            "tool_calls": reply.tool_calls.iter().map(|c| json!({"name": c.name, "arguments": c.arguments})).collect::<Vec<_>>()}));

        // Assistant message goes back without thinking.
        let mut am = json!({"role": "assistant", "content": reply.content});
        if !reply.tool_calls.is_empty() {
            am["tool_calls"] = reply
                .tool_calls
                .iter()
                .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}}))
                .collect();
        }
        messages.push(am);
        if !reply.content.is_empty() {
            last_goal = reply.content.clone();
        }

        if reply.tool_calls.is_empty() {
            break Outcome::Done { answer: reply.content };
        }

        for call in &reply.tool_calls {
            rep.tool_calls += 1;
            let args: Value = match serde_json::from_str(&call.arguments) {
                Ok(v @ Value::Object(_)) => v,
                Ok(Value::Null) | Err(_) if call.arguments.trim().is_empty() => json!({}),
                _ => {
                    messages.push(json!({"role": "tool", "tool_call_id": call.id,
                        "content": format!("soro: arguments for `{}` are not a JSON object: {}", call.name, cut(&call.arguments, 200))}));
                    continue;
                }
            };
            let sig = format!("{}|{}", call.name, soro_core::tool::canonical(&args));
            if last_sig.as_deref() == Some(&sig) {
                repeats += 1;
            } else {
                repeats = 0;
                last_sig = Some(sig);
            }

            let content = match router.tool(&call.name) {
                None => format!("soro: unknown tool `{}`. Use one of the tools offered.", call.name),
                Some(t) => {
                    let writes = t.effect != SideEffect::Read;
                    let approved = !writes || approval.yes_all || approval.yes_for.iter().any(|y| y == &call.name);
                    if writes && approval.plan_only {
                        rep.writes_proposed.push(json!({"tool": call.name, "arguments": args}));
                        log.ev("gate", json!({"tool": call.name, "decision": "proposed"}));
                        format!("soro: plan-only mode, `{}` was NOT run. It is recorded as a proposed action for the user. \
                                 Continue with read-only steps or finish.", call.name)
                    } else if writes && !approved && !(approval.interactive && ask_user(&call.name, &args)) {
                        rep.writes_declined.push(call.name.clone());
                        log.ev("gate", json!({"tool": call.name, "decision": "declined"}));
                        format!("soro: the user did not approve `{}`; it was NOT run. Do not retry it; continue without it \
                                 or explain what you would need.", call.name)
                    } else {
                        if writes {
                            log.ev("gate", json!({"tool": call.name, "decision": "approved"}));
                        }
                        used.insert(call.name.clone());
                        match state.call(&call.name, args.clone()).await {
                            Ok(r) => {
                                let text = result_text(&r);
                                let ok = r.get("isError").and_then(Value::as_bool) != Some(true);
                                if writes && ok {
                                    rep.writes_run.push(call.name.clone());
                                }
                                log.ev("tool_result", json!({"tool": call.name, "ok": ok, "chars": text.len(),
                                    "guard_replay": r.pointer("/_meta/soro~1guard/replay").is_some()}));
                                if text.contains("with identical arguments and nothing else changed") {
                                    repeats = repeats.max(2); // guard says no progress
                                }
                                cut(&text, cfg.max_result_chars)
                            }
                            Err((_, m)) => format!("soro: {m}"),
                        }
                    }
                }
            };
            messages.push(json!({"role": "tool", "tool_call_id": call.id, "content": content}));
        }

        if repeats >= 2 {
            if nudged {
                break 'run Outcome::Stuck { detail: format!("repeated the same call after a warning: {}", last_sig.clone().unwrap_or_default()) };
            }
            nudged = true;
            log.ev("stuck_warning", json!({"signature": last_sig}));
            messages.push(json!({"role": "user", "content":
                "soro: you are repeating the same tool call and it is not making progress. Stop calling it. \
                 Summarise what you found so far and give your final answer, or say what is blocking you."}));
        }
    };

    rep.outcome = outcome;
    log.ev("end", json!({"outcome": rep.outcome, "steps": rep.steps, "tool_calls": rep.tool_calls,
        "writes_run": rep.writes_run, "writes_declined": rep.writes_declined, "writes_proposed": rep.writes_proposed,
        "prompt_tokens": rep.prompt_tokens, "completion_tokens": rep.completion_tokens,
        "wall_ms": started.elapsed().as_millis() as u64}));
    Ok(rep)
}

/// Terminal confirmation for a write. Reads one line from stdin.
fn ask_user(tool: &str, args: &Value) -> bool {
    eprint!("\nsoro: the agent wants to run `{tool}` with {}\n      allow? [y/N] ", cut(&args.to_string(), 500));
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}
