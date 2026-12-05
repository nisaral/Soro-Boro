//! Static audit of MCP tool definitions (port of `soro_audit --dry-run`).
//!
//! Matches the Python report fields for the static part: declared hints, `has_explicit_hints`,
//! `missing_hint_count`. Adds two checks the Python version does not have:
//! - `hint_conflict`: name says mutate (`delete_*`, `write_*`, ...) but `readOnlyHint: true`.
//! - `destructive_unflagged`: description uses destructive words but no `destructiveHint` was declared.
//!
//! Dynamic verification (call each tool twice in a sandbox and diff state) stays in Python for now.

use serde::Serialize;
use serde_json::Value;

use crate::guard::SideEffect;
use crate::tool::ToolCard;

const MUTATING_VERBS: &[&str] =
    &["create", "delete", "write", "update", "set", "add", "remove", "insert", "append", "drop", "truncate", "destroy", "move", "edit"];
const DESTRUCTIVE_WORDS: &[&str] =
    &["delete", "drop", "truncate", "destroy", "wipe", "remove", "kill", "terminate", "overwrite", "purge", "format", "reboot"];

#[derive(Debug, Serialize, PartialEq)]
pub struct DeclaredHints {
    #[serde(rename = "readOnlyHint")]
    pub read_only: Option<bool>,
    #[serde(rename = "idempotentHint")]
    pub idempotent: Option<bool>,
    #[serde(rename = "destructiveHint")]
    pub destructive: Option<bool>,
    #[serde(rename = "openWorldHint")]
    pub open_world: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct ToolAudit {
    pub name: String,
    pub declared_hints: DeclaredHints,
    pub has_explicit_hints: bool,
    pub side_effect: SideEffect,
    pub findings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct AuditReport {
    pub total_tools: usize,
    pub missing_hint_count: usize,
    pub hint_conflict_count: usize,
    pub destructive_unflagged_count: usize,
    pub tool_audits: Vec<ToolAudit>,
}

/// Python reads hints from `annotations` first and falls back to top-level keys; so do we.
fn hint(raw: &Value, key: &str) -> Option<bool> {
    raw.get("annotations").and_then(|a| a.get(key)).filter(|v| !v.is_null()).or_else(|| raw.get(key)).and_then(Value::as_bool)
}

fn name_is_mutating(name: &str) -> bool {
    let wrapped = format!("_{name}_");
    MUTATING_VERBS.iter().any(|v| name.starts_with(v) || wrapped.contains(&format!("_{v}_")))
}

fn has_word(text: &str, words: &[&str]) -> bool {
    let lower = text.to_lowercase();
    lower.split(|c: char| !c.is_alphanumeric()).any(|w| words.iter().any(|d| w == *d || w.strip_suffix('s') == Some(d) || w.strip_suffix("es") == Some(d)))
}

/// Audit raw MCP `tools/list` entries.
pub fn audit_tools(server: &str, raw_tools: &[Value]) -> AuditReport {
    let mut audits = Vec::new();
    for raw in raw_tools {
        let name = raw.get("name").and_then(Value::as_str).unwrap_or("unnamed").to_string();
        let desc = raw.get("description").and_then(Value::as_str).unwrap_or_default();
        let declared = DeclaredHints {
            read_only: hint(raw, "readOnlyHint"),
            idempotent: hint(raw, "idempotentHint"),
            destructive: hint(raw, "destructiveHint"),
            open_world: hint(raw, "openWorldHint"),
        };
        let has_explicit_hints =
            [declared.read_only, declared.idempotent, declared.destructive, declared.open_world].iter().any(Option::is_some);

        let mut findings = Vec::new();
        if declared.read_only == Some(true) && name_is_mutating(&name) {
            findings.push("hint_conflict: name suggests a mutation but readOnlyHint is true".into());
        }
        if declared.read_only != Some(true) && declared.destructive.is_none() && has_word(desc, DESTRUCTIVE_WORDS) {
            findings.push("destructive_unflagged: description mentions a destructive action but destructiveHint is not declared".into());
        }
        if !has_explicit_hints {
            findings.push("missing_hints: no annotations; agents must treat this tool as a destructive, non-idempotent write".into());
        }

        let card = ToolCard::from_mcp(server, raw).unwrap_or(ToolCard {
            server: server.into(),
            name: name.clone(),
            description: desc.into(),
            input_schema: Value::Null,
            annotations: Value::Null,
        });
        audits.push(ToolAudit { name, declared_hints: declared, has_explicit_hints, side_effect: SideEffect::of(&card), findings });
    }
    AuditReport {
        total_tools: audits.len(),
        missing_hint_count: audits.iter().filter(|a| !a.has_explicit_hints).count(),
        hint_conflict_count: audits.iter().filter(|a| a.findings.iter().any(|f| f.starts_with("hint_conflict"))).count(),
        destructive_unflagged_count: audits.iter().filter(|a| a.findings.iter().any(|f| f.starts_with("destructive_unflagged"))).count(),
        tool_audits: audits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flags_missing_conflict_and_destructive() {
        let tools = vec![
            json!({"name":"delete_file","description":"Deletes a file","annotations":{"readOnlyHint":true}}),
            json!({"name":"purge_cache","description":"Purges the cache"}),
            json!({"name":"get_x","description":"Get x","annotations":{"readOnlyHint":true}}),
            json!({"name":"legacy","description":"x","readOnlyHint":false}),
        ];
        let r = audit_tools("s", &tools);
        assert_eq!(r.total_tools, 4);
        assert_eq!(r.missing_hint_count, 1); // purge_cache; legacy has a top-level hint
        assert_eq!(r.hint_conflict_count, 1);
        assert_eq!(r.destructive_unflagged_count, 1);
        assert_eq!(r.tool_audits[3].declared_hints.read_only, Some(false));
    }
}
