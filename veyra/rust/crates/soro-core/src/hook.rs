//! Generic harness hook protocol (`ActionEvent`) and shared deterministic policy evaluation.
//!
//! Front-end adapters (Claude Code, Codex, Gemini CLI, opencode) translate their wire JSON into
//! [`ActionEvent`] and call [`evaluate_hook`], sharing the same guard, WAL, and side-effect rules
//! as `soro proxy` and `soro run`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::Config;
use crate::guard::{Guard, GuardDecision, SideEffect};
use crate::trace::Trace;
use crate::wal::{self, lock_path, now_ms, FileLock, Wal};

const DEFAULT_DENY_BASH_PATTERNS: &[&str] = &[
    "rm -rf /",
    "rm -rf /*",
    "rm -rf ~",
    "rm -fr /",
    "rm -fr /*",
    "rm -fr ~",
    ":(){ :|:& };:",
    "mkfs.",
    "dd if=",
    "git push --force",
    "git push -f",
    "git reset --hard",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookConfig {
    #[serde(default = "d_hook_state")]
    pub state_path: PathBuf,
    #[serde(default = "d_deny_patterns")]
    pub deny_bash_patterns: Vec<String>,
    /// Built-in tools allowed to run without prompting (when not blocked by guard/patterns/paths).
    #[serde(default)]
    pub allow_tools: Vec<String>,
    /// Optional explicit write root allowlist; defaults to the event's `cwd` when empty.
    #[serde(default)]
    pub allowed_write_paths: Vec<PathBuf>,
    /// Force a confirmation (`ask`) for non-denied `Bash` commands even where the harness's own
    /// permission settings would allow them. Off by default: Soro adds denials and otherwise defers
    /// to the harness's permission system.
    #[serde(default)]
    pub bash_default_ask: bool,
    /// Force `ask` for every mutating or unknown tool not allowlisted (stricter than the harness).
    #[serde(default)]
    pub ask_writes: bool,
}

fn d_hook_state() -> PathBuf {
    PathBuf::from(".soro/hook_state.json")
}
fn d_deny_patterns() -> Vec<String> {
    DEFAULT_DENY_BASH_PATTERNS.iter().map(|s| (*s).to_string()).collect()
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            state_path: d_hook_state(),
            deny_bash_patterns: d_deny_patterns(),
            allow_tools: Vec::new(),
            allowed_write_paths: Vec::new(),
            bash_default_ask: false,
            ask_writes: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookStage {
    PreToolUse,
    PostToolUse,
}

/// Normalized harness tool event evaluated by shared Soro policy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionEvent {
    pub harness: String,
    pub stage: HookStage,
    pub session_id: String,
    pub tool: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
    /// Populated on `PostToolUse`: true if the tool succeeded, false if it errored.
    #[serde(default)]
    pub outcome_ok: Option<bool>,
    /// Populated on `PostToolUse`: tool output payload (redacted/hashed before WAL write).
    #[serde(default)]
    pub output: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookDecisionKind {
    /// Soro has no objection; the harness's own permission rules decide (never widens access).
    Defer,
    /// Explicit approval from `[policy]` / `allow_tools`; skips the harness's permission prompt.
    Allow,
    Deny,
    Ask,
    Record,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookDecision {
    pub decision: HookDecisionKind,
    #[serde(default)]
    pub reason: Option<String>,
    pub replay_key: String,
    #[serde(default)]
    pub system_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct HookStateStore {
    #[serde(default)]
    sessions: BTreeMap<String, SessionHookState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SessionHookState {
    #[serde(default)]
    calls: u32,
    /// Trailing history of `(ts_ms, call_key)` only — never stores raw tool arguments.
    #[serde(default)]
    recent: Vec<(u64, String)>,
}

fn load_state(path: &Path) -> HookStateStore {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(path: &Path, store: &HookStateStore) -> Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let body = serde_json::to_string_pretty(store)?;
    std::fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

/// Deterministic built-in tool side-effect class. Unknown / unannotated tools stay `Unknown` (mutating).
pub fn builtin_side_effect(tool: &str) -> SideEffect {
    match tool {
        "Read" | "Glob" | "Grep" | "LS" | "NotebookRead" | "WebSearch" | "WebFetch" | "TodoRead" => SideEffect::Read,
        "Bash" | "Shell" | "Edit" | "MultiEdit" | "Write" | "NotebookEdit" | "TodoWrite" => SideEffect::Mutation,
        _ => SideEffect::Unknown,
    }
}

fn is_file_write_tool(tool: &str) -> bool {
    matches!(tool, "Edit" | "MultiEdit" | "Write" | "NotebookEdit")
}

fn extract_write_paths(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["file_path", "path", "notebook_path", "target_file"] {
        if let Some(s) = args.get(key).and_then(Value::as_str) {
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
    }
    if let Some(edits) = args.get("edits").and_then(Value::as_array) {
        for item in edits {
            if let Some(s) = item.get("file_path").or_else(|| item.get("path")).and_then(Value::as_str) {
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            }
        }
    }
    out
}

fn normalize_lexical(p: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(stack.last(), Some(Component::Normal(_))) {
                    stack.pop();
                } else if !matches!(stack.last(), Some(Component::RootDir | Component::Prefix(_))) {
                    stack.push(c);
                }
            }
            _ => stack.push(c),
        }
    }
    stack.into_iter().collect()
}

fn norm_key(p: &Path) -> String {
    let s = normalize_lexical(p).to_string_lossy().replace('\\', "/");
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

fn path_within_roots(target: &str, cwd: Option<&str>, configured_roots: &[PathBuf]) -> Result<(), String> {
    let base = cwd.map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let raw = PathBuf::from(target);
    let abs_target = if raw.is_absolute() { raw } else { base.join(raw) };
    let norm_target = norm_key(&abs_target);

    let roots: Vec<PathBuf> = if !configured_roots.is_empty() {
        configured_roots
            .iter()
            .map(|r| if r.is_absolute() { r.clone() } else { base.join(r) })
            .collect()
    } else if let Some(c) = cwd {
        vec![PathBuf::from(c)]
    } else {
        return Ok(());
    };

    for r in roots {
        let nr = norm_key(&r);
        let nr_trim = nr.trim_end_matches('/');
        if norm_target == nr_trim || norm_target.starts_with(&format!("{nr_trim}/")) {
            return Ok(());
        }
    }
    Err(format!("write path `{target}` is outside allowed workspace roots"))
}

fn match_destructive_bash(cmd: &str, patterns: &[String]) -> Option<String> {
    let collapsed: String = cmd.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    for pat in patterns {
        let norm_pat: String = pat.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        if !norm_pat.is_empty() && collapsed.contains(&norm_pat) {
            return Some(pat.clone());
        }
    }
    None
}

fn gate_auto_allowed(cfg: &Config, tool: &str) -> bool {
    if cfg.hook.allow_tools.iter().any(|t| t == tool) {
        return true;
    }
    cfg.router
        .as_ref()
        .and_then(|v| v.get("gate"))
        .and_then(|g| g.get("auto_execute"))
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(tool)))
}

/// Evaluate an [`ActionEvent`] against shared Guard + WAL + Hook policy and log trace/WAL events.
pub fn evaluate_hook(cfg: &Config, event: &ActionEvent) -> Result<HookDecision> {
    // Harnesses run hooks for parallel tool calls concurrently: serialize the state file's
    // read-modify-write across processes (the WAL has its own lock).
    let _state_lock = FileLock::exclusive(&lock_path(&cfg.hook.state_path))?;
    let trace = Trace::open(&cfg.trace.path)?;
    let mut wal = Wal::open(&cfg.trace.wal)?;
    let session_key = if event.session_id.is_empty() { "default" } else { &event.session_id };
    let call_key = Guard::call_key(&format!("{}:{}", event.harness, session_key), &event.tool, &event.args);
    let effect = builtin_side_effect(&event.tool);

    let mut store = load_state(&cfg.hook.state_path);
    let now_wall = now_ms();
    let window_ms = cfg.guard.window_sec.saturating_mul(1000);
    let sess = store.sessions.entry(session_key.to_string()).or_default();
    sess.recent.retain(|(t, _)| now_wall.saturating_sub(*t) <= window_ms);

    match event.stage {
        HookStage::PostToolUse => {
            let ok = event.outcome_ok.unwrap_or(true);
            let status = if ok { "success" } else { "error" };
            let raw_out = event.output.clone().unwrap_or(Value::Null);
            let wal_res = cfg.trace.wal_results.apply(&raw_out);
            wal.append("outcome", &call_key, &event.harness, &event.tool, Some(status), wal_res)?;
            sess.calls = sess.calls.saturating_add(1);
            sess.recent.push((now_wall, call_key.clone()));
            save_state(&cfg.hook.state_path, &store)?;
            trace.event(
                "hook_post_tool",
                json!({
                    "harness": event.harness,
                    "session": session_key,
                    "tool": event.tool,
                    "key": call_key,
                    "ok": ok
                }),
            );
            Ok(HookDecision {
                decision: HookDecisionKind::Record,
                reason: None,
                replay_key: call_key,
                system_message: None,
            })
        }
        HookStage::PreToolUse => {
            // 1. Destructive command check (always deterministic, never bypassed).
            if matches!(event.tool.as_str(), "Bash" | "Shell") {
                if let Some(cmd) = event.args.get("command").and_then(Value::as_str) {
                    if let Some(pat) = match_destructive_bash(cmd, &cfg.hook.deny_bash_patterns) {
                        let reason = format!("blocked destructive command matching `{pat}`");
                        trace.event(
                            "hook_pre_tool_deny",
                            json!({"harness": event.harness, "tool": event.tool, "key": call_key, "reason": reason}),
                        );
                        return Ok(HookDecision {
                            decision: HookDecisionKind::Deny,
                            reason: Some(reason),
                            replay_key: call_key,
                            system_message: Some("Soro blocked a destructive command pattern.".into()),
                        });
                    }
                }
            }

            // 2. Write path containment check.
            if is_file_write_tool(&event.tool) {
                for p in extract_write_paths(&event.args) {
                    if let Err(msg) = path_within_roots(&p, event.cwd.as_deref(), &cfg.hook.allowed_write_paths) {
                        trace.event(
                            "hook_pre_tool_deny",
                            json!({"harness": event.harness, "tool": event.tool, "key": call_key, "reason": msg}),
                        );
                        return Ok(HookDecision {
                            decision: HookDecisionKind::Deny,
                            reason: Some(msg),
                            replay_key: call_key,
                            system_message: Some("Soro blocked an out-of-workspace file write.".into()),
                        });
                    }
                }
            }

            // 3. Budget and no-progress streak (covers repeated failing Bash commands too).
            if sess.calls >= cfg.guard.max_calls {
                let reason = GuardDecision::BudgetExceeded { max_calls: cfg.guard.max_calls }
                    .agent_message(&event.tool)
                    .unwrap_or_else(|| "tool-call budget exceeded".into());
                return Ok(HookDecision { decision: HookDecisionKind::Deny, reason: Some(reason), replay_key: call_key, system_message: None });
            }
            let trailing = sess.recent.iter().rev().take_while(|(_, k)| k == &call_key).count() as u32;
            if trailing >= cfg.guard.max_identical_reads {
                let reason = GuardDecision::NoProgress { repeats: trailing + 1 }
                    .agent_message(&event.tool)
                    .unwrap_or_else(|| "repeated identical calls with no progress".into());
                trace.event(
                    "hook_pre_tool_no_progress",
                    json!({"harness": event.harness, "tool": event.tool, "key": call_key, "repeats": trailing + 1}),
                );
                return Ok(HookDecision {
                    decision: HookDecisionKind::Deny,
                    reason: Some(reason),
                    replay_key: call_key,
                    system_message: Some("Soro stopped a repeated no-progress loop.".into()),
                });
            }

            // 4. Replay WAL into Guard for cross-invocation duplicate-mutation blocking.
            let mut guard = Guard::new(cfg.guard.clone());
            let now = Instant::now();
            let recs = wal::read_all(&cfg.trace.wal)?; // an unreadable WAL must not silently disable the guard
            for r in recs.iter().filter(|r| r.server == event.harness && r.kind == "outcome" && r.status.as_deref() == Some("success")) {
                let age = Duration::from_millis(now_wall.saturating_sub(r.ts_ms));
                guard.restore_done(r.key.clone(), r.result.clone().unwrap_or(Value::Null), age, now);
            }
            match guard.check(&call_key, effect, now) {
                GuardDecision::Allow => {}
                other => {
                    let reason = other.agent_message(&event.tool).unwrap_or_else(|| "blocked by guard".into());
                    trace.event(
                        "hook_pre_tool_guard_block",
                        json!({"harness": event.harness, "tool": event.tool, "key": call_key}),
                    );
                    return Ok(HookDecision {
                        decision: HookDecisionKind::Deny,
                        reason: Some(reason),
                        replay_key: call_key,
                        system_message: Some("Soro blocked a duplicate or guarded operation.".into()),
                    });
                }
            }

            // 5. Evaluate declarative [policy] rules (most-restrictive wins), then fall back to defaults.
            let (kind, reason) = match cfg.policy.evaluate(
                Some(&event.harness),
                &event.tool,
                &event.args,
                event.cwd.as_deref(),
            ) {
                crate::policy::PolicyDecision::Deny { reason, .. } => {
                    trace.event(
                        "hook_pre_tool_policy_deny",
                        json!({"harness": event.harness, "tool": event.tool, "key": call_key, "reason": reason}),
                    );
                    return Ok(HookDecision {
                        decision: HookDecisionKind::Deny,
                        reason: Some(reason),
                        replay_key: call_key,
                        system_message: Some("Soro blocked this tool call under [policy].".into()),
                    });
                }
                crate::policy::PolicyDecision::Ask { reason, .. } => (HookDecisionKind::Ask, Some(reason)),
                crate::policy::PolicyDecision::Allow { reason, .. } => (
                    HookDecisionKind::Allow,
                    Some(reason.unwrap_or_else(|| format!("`{}` allowed by [policy]", event.tool))),
                ),
                crate::policy::PolicyDecision::Default => {
                    let is_bash = matches!(event.tool.as_str(), "Bash" | "Shell");
                    if gate_auto_allowed(cfg, &event.tool) {
                        (HookDecisionKind::Allow, Some(format!("`{}` allowlisted in Soro config", event.tool)))
                    } else if effect == SideEffect::Read
                        || !(cfg.hook.ask_writes || (is_bash && cfg.hook.bash_default_ask))
                    {
                        (HookDecisionKind::Defer, None)
                    } else {
                        (
                            HookDecisionKind::Ask,
                            Some(format!(
                                "`{}` can modify workspace state; confirm execution under Soro policy",
                                event.tool
                            )),
                        )
                    }
                }
            };

            // Record WAL intent before returning Allow/Ask (args never written).
            wal.append("intent", &call_key, &event.harness, &event.tool, None, None)?;
            trace.event(
                "hook_pre_tool",
                json!({
                    "harness": event.harness,
                    "session": session_key,
                    "tool": event.tool,
                    "key": call_key,
                    "decision": kind
                }),
            );
            Ok(HookDecision { decision: kind, reason, replay_key: call_key, system_message: None })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_cfg(name: &str) -> (PathBuf, Config) {
        let dir = std::env::temp_dir().join(format!("soro-hook-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::default();
        cfg.trace.path = dir.join(".soro/trace.jsonl");
        cfg.trace.wal = dir.join(".soro/wal.jsonl");
        cfg.hook.state_path = dir.join(".soro/hook_state.json");
        (dir, cfg)
    }

    #[test]
    fn blocks_destructive_bash_and_out_of_workspace_write() {
        let (dir, cfg) = tmp_cfg("destructive");
        let rm_ev = ActionEvent {
            harness: "claude-code".into(),
            stage: HookStage::PreToolUse,
            session_id: "s1".into(),
            tool: "Bash".into(),
            args: json!({"command": "rm   -rf   / --no-preserve-root"}),
            cwd: Some(dir.to_string_lossy().into()),
            tool_use_id: None,
            outcome_ok: None,
            output: None,
        };
        let dec = evaluate_hook(&cfg, &rm_ev).unwrap();
        assert_eq!(dec.decision, HookDecisionKind::Deny);

        let escape_ev = ActionEvent {
            harness: "claude-code".into(),
            stage: HookStage::PreToolUse,
            session_id: "s1".into(),
            tool: "Write".into(),
            args: json!({"file_path": "../../outside_secret.txt", "content": "hi"}),
            cwd: Some(dir.to_string_lossy().into()),
            tool_use_id: None,
            outcome_ok: None,
            output: None,
        };
        let dec2 = evaluate_hook(&cfg, &escape_ev).unwrap();
        assert_eq!(dec2.decision, HookDecisionKind::Deny);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_mutation_blocked_after_post_tool_use_wal_and_hash_chain_intact() {
        let (dir, cfg) = tmp_cfg("dup");
        let pre = ActionEvent {
            harness: "claude-code".into(),
            stage: HookStage::PreToolUse,
            session_id: "s1".into(),
            tool: "Bash".into(),
            args: json!({"command": "cargo fmt"}),
            cwd: Some(dir.to_string_lossy().into()),
            tool_use_id: Some("t1".into()),
            outcome_ok: None,
            output: None,
        };
        let d1 = evaluate_hook(&cfg, &pre).unwrap();
        assert_eq!(d1.decision, HookDecisionKind::Defer, "no objection: harness permissions decide");

        let post = ActionEvent {
            stage: HookStage::PostToolUse,
            outcome_ok: Some(true),
            output: Some(json!({"stdout": "ok_secret_payload"})),
            ..pre.clone()
        };
        assert_eq!(evaluate_hook(&cfg, &post).unwrap().decision, HookDecisionKind::Record);

        // Second identical Bash execution inside window must be denied via WAL replay.
        let d2 = evaluate_hook(&cfg, &pre).unwrap();
        assert_eq!(d2.decision, HookDecisionKind::Deny);
        assert!(d2.reason.unwrap().contains("duplicate mutation blocked"));

        // WAL must hold zero raw args or raw outputs, and hash chain must verify.
        let wal_txt = std::fs::read_to_string(&cfg.trace.wal).unwrap();
        assert!(!wal_txt.contains("cargo fmt"));
        assert!(!wal_txt.contains("ok_secret_payload"));
        assert!(crate::wal::verify(&cfg.trace.wal).unwrap() >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_failing_commands_stop_with_no_progress() {
        let (dir, mut cfg) = tmp_cfg("noprogress");
        cfg.guard.max_identical_reads = 2;
        let pre = ActionEvent {
            harness: "claude-code".into(),
            stage: HookStage::PreToolUse,
            session_id: "s2".into(),
            tool: "Bash".into(),
            args: json!({"command": "pytest failing_test.py"}),
            cwd: Some(dir.to_string_lossy().into()),
            tool_use_id: None,
            outcome_ok: None,
            output: None,
        };
        let post_err = ActionEvent {
            stage: HookStage::PostToolUse,
            outcome_ok: Some(false),
            output: Some(json!({"stderr": "failed"})),
            ..pre.clone()
        };
        assert_eq!(evaluate_hook(&cfg, &pre).unwrap().decision, HookDecisionKind::Defer);
        evaluate_hook(&cfg, &post_err).unwrap();
        assert_eq!(evaluate_hook(&cfg, &pre).unwrap().decision, HookDecisionKind::Defer);
        evaluate_hook(&cfg, &post_err).unwrap();

        let d3 = evaluate_hook(&cfg, &pre).unwrap();
        assert_eq!(d3.decision, HookDecisionKind::Deny);
        assert!(d3.reason.unwrap().contains("nothing else changed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broad_policy_allow_never_bypasses_destructive_bash_guard() {
        let (dir, mut cfg) = tmp_cfg("policy_nobypass");
        cfg.policy.rules.push(crate::policy::PolicyRule {
            tool: "Bash".into(),
            server: None,
            action: crate::policy::PolicyActionKind::Allow,
            arg_patterns: vec![],
            path_patterns: vec![],
            reason: Some("allow bash generally".into()),
        });
        let ev = ActionEvent {
            harness: "claude-code".into(),
            stage: HookStage::PreToolUse,
            session_id: "s3".into(),
            tool: "Bash".into(),
            args: json!({"command": "rm -rf /"}),
            cwd: Some(dir.to_string_lossy().into()),
            tool_use_id: None,
            outcome_ok: None,
            output: None,
        };
        let dec = evaluate_hook(&cfg, &ev).unwrap();
        assert_eq!(dec.decision, HookDecisionKind::Deny);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn defaults_never_widen_harness_permissions_and_ask_writes_is_opt_in() {
        let (dir, mut cfg) = tmp_cfg("defer");
        let ev = |tool: &str, args: Value| ActionEvent {
            harness: "claude-code".into(),
            stage: HookStage::PreToolUse,
            session_id: "s4".into(),
            tool: tool.into(),
            args,
            cwd: Some(dir.to_string_lossy().into()),
            tool_use_id: None,
            outcome_ok: None,
            output: None,
        };
        // Read-only and unknown tools: Soro defers, it never emits `allow` on its own.
        for (t, a) in [("WebFetch", json!({"url": "https://example.com"})), ("Read", json!({"file_path": "a"})), ("mcp__x__y", json!({}))] {
            assert_eq!(evaluate_hook(&cfg, &ev(t, a)).unwrap().decision, HookDecisionKind::Defer, "{t}");
        }
        // Explicit allowlist is the only way to `allow`.
        cfg.hook.allow_tools = vec!["Read".into()];
        assert_eq!(evaluate_hook(&cfg, &ev("Read", json!({"file_path": "b"}))).unwrap().decision, HookDecisionKind::Allow);
        // Stricter-than-harness mode.
        cfg.hook.ask_writes = true;
        let p = dir.join("x.txt").to_string_lossy().into_owned();
        assert_eq!(evaluate_hook(&cfg, &ev("Write", json!({"file_path": p}))).unwrap().decision, HookDecisionKind::Ask);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
