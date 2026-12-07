//! Harness hook CLI adapters (`soro hook <harness>`).
//!
//! Reads JSON from stdin, translates into [`soro_core::ActionEvent`], evaluates shared
//! Soro policy/guard/WAL, and emits harness-specific JSON on stdout.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde_json::{json, Value};
use soro_core::{evaluate_hook, ActionEvent, Config, HookDecision, HookDecisionKind, HookStage};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Harness {
    ClaudeCode,
    Generic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum StageArg {
    PreToolUse,
    PostToolUse,
}

pub fn load_hook_config(cli_config: &Path, cwd: Option<&str>) -> Result<Config> {
    if cli_config.exists() {
        return Config::load(cli_config);
    }
    if let Some(dir) = cwd {
        let candidate = Path::new(dir).join("soro.toml");
        if candidate.exists() {
            return Config::load(&candidate);
        }
        let mut cfg = Config::default();
        let base = PathBuf::from(dir);
        cfg.lock.path = base.join(&cfg.lock.path);
        cfg.trace.path = base.join(&cfg.trace.path);
        cfg.trace.wal = base.join(&cfg.trace.wal);
        cfg.hook.state_path = base.join(&cfg.hook.state_path);
        return Ok(cfg);
    }
    Ok(Config::default())
}

fn detect_post_error(payload: &Value) -> bool {
    let resp = payload.get("tool_response").or_else(|| payload.get("tool_output"));
    let Some(v) = resp else {
        return payload.get("is_error").and_then(Value::as_bool).unwrap_or(false);
    };
    if v.get("isError").and_then(Value::as_bool) == Some(true)
        || v.get("is_error").and_then(Value::as_bool) == Some(true)
        || v.get("interrupted").and_then(Value::as_bool) == Some(true)
    {
        return true;
    }
    if let Some(code) = v.get("exitCode").or_else(|| v.get("exit_code")).and_then(Value::as_i64) {
        return code != 0;
    }
    false
}

pub fn parse_claude_payload(raw: &str, stage_override: Option<StageArg>) -> Result<ActionEvent> {
    let v: Value = serde_json::from_str(raw).context("invalid Claude Code hook JSON on stdin")?;
    let event_name = v.get("hook_event_name").and_then(Value::as_str).unwrap_or("PreToolUse");
    let stage = match stage_override {
        Some(StageArg::PreToolUse) => HookStage::PreToolUse,
        Some(StageArg::PostToolUse) => HookStage::PostToolUse,
        None => match event_name {
            "PreToolUse" => HookStage::PreToolUse,
            "PostToolUse" => HookStage::PostToolUse,
            other => bail!("unsupported Claude Code hook_event_name: {other:?}"),
        },
    };
    let tool = v
        .get("tool_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("missing `tool_name` in hook payload")?
        .to_string();
    let args = v.get("tool_input").cloned().unwrap_or_else(|| json!({}));
    let session_id = v.get("session_id").and_then(Value::as_str).unwrap_or("default").to_string();
    let cwd = v.get("cwd").and_then(Value::as_str).map(ToString::to_string);
    let tool_use_id = v.get("tool_use_id").and_then(Value::as_str).map(ToString::to_string);
    let (outcome_ok, output) = if stage == HookStage::PostToolUse {
        let out = v.get("tool_response").or_else(|| v.get("tool_output")).cloned();
        (Some(!detect_post_error(&v)), out)
    } else {
        (None, None)
    };
    Ok(ActionEvent {
        harness: "claude-code".into(),
        stage,
        session_id,
        tool,
        args,
        cwd,
        tool_use_id,
        outcome_ok,
        output,
    })
}

pub fn format_claude_output(stage: HookStage, dec: &HookDecision) -> Value {
    match stage {
        HookStage::PreToolUse => {
            let perm = match dec.decision {
                // No opinion: emit no decision so Claude Code's own permission rules apply.
                HookDecisionKind::Defer | HookDecisionKind::Record => return json!({}),
                HookDecisionKind::Allow => "allow",
                HookDecisionKind::Deny => "deny",
                HookDecisionKind::Ask => "ask",
            };
            let mut specific = json!({
                "hookEventName": "PreToolUse",
                "permissionDecision": perm,
            });
            if let Some(reason) = &dec.reason {
                specific["permissionDecisionReason"] = Value::String(reason.clone());
            }
            let mut out = json!({ "hookSpecificOutput": specific });
            if let Some(msg) = &dec.system_message {
                out["systemMessage"] = Value::String(msg.clone());
            }
            out
        }
        HookStage::PostToolUse => json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse"
            }
        }),
    }
}

/// Run a hook and exit. Errors **fail closed** on PreToolUse: exit code 2, which Claude Code (and
/// the generic protocol) treats as "block this tool call", with the reason on stderr. Any other
/// non-zero code would let the tool run unchecked. PostToolUse errors exit 1 (non-blocking).
pub fn run(harness: Harness, stage_override: Option<StageArg>, cli_config: &Path) -> ! {
    let mut raw = String::new();
    let read = std::io::stdin().read_to_string(&mut raw);
    let is_post = match stage_override {
        Some(s) => s == StageArg::PostToolUse,
        None => serde_json::from_str::<Value>(raw.trim()).ok().is_some_and(|v| {
            matches!(v.get("hook_event_name").or_else(|| v.get("stage")).and_then(Value::as_str),
                Some("PostToolUse" | "post_tool_use"))
        }),
    };
    let res = read.context("reading hook stdin").and_then(|_| run_inner(harness, stage_override, cli_config, &raw));
    match res {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("soro hook error (tool call {}): {e:#}", if is_post { "not recorded" } else { "blocked" });
            std::process::exit(if is_post { 1 } else { 2 });
        }
    }
}

fn run_inner(harness: Harness, stage_override: Option<StageArg>, cli_config: &Path, raw: &str) -> Result<()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("empty hook stdin payload");
    }

    match harness {
        Harness::ClaudeCode => {
            let event = parse_claude_payload(trimmed, stage_override)?;
            let cfg = load_hook_config(cli_config, event.cwd.as_deref())?;
            let dec = evaluate_hook(&cfg, &event)?;
            let out = format_claude_output(event.stage, &dec);
            println!("{}", serde_json::to_string(&out)?);
            Ok(())
        }
        Harness::Generic => {
            let mut event: ActionEvent = serde_json::from_str(trimmed).context("invalid ActionEvent JSON on stdin")?;
            if let Some(s) = stage_override {
                event.stage = match s {
                    StageArg::PreToolUse => HookStage::PreToolUse,
                    StageArg::PostToolUse => HookStage::PostToolUse,
                };
            }
            let cfg = load_hook_config(cli_config, event.cwd.as_deref())?;
            let dec = evaluate_hook(&cfg, &event)?;
            println!("{}", serde_json::to_string(&dec)?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_pre_and_post_and_formats_output() {
        let pre_json = r#"{
            "session_id": "sess-1",
            "cwd": "/tmp/proj",
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "git push --force"},
            "tool_use_id": "toolu_123"
        }"#;
        let ev = parse_claude_payload(pre_json, None).unwrap();
        assert_eq!(ev.stage, HookStage::PreToolUse);
        assert_eq!(ev.tool, "Bash");
        assert_eq!(ev.session_id, "sess-1");

        let out = format_claude_output(
            HookStage::PreToolUse,
            &HookDecision {
                decision: HookDecisionKind::Deny,
                reason: Some("blocked force push".into()),
                replay_key: "k".into(),
                system_message: Some("blocked".into()),
            },
        );
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
        assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(out["hookSpecificOutput"]["permissionDecisionReason"], "blocked force push");

        let post_err = r#"{
            "session_id": "sess-1",
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": "pytest"},
            "tool_response": {"exitCode": 1, "stderr": "boom"}
        }"#;
        let ev2 = parse_claude_payload(post_err, None).unwrap();
        assert_eq!(ev2.stage, HookStage::PostToolUse);
        assert_eq!(ev2.outcome_ok, Some(false));
    }
}
