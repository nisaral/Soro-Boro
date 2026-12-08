//! Declarative `[policy]` rules for tool governance across gateway, hooks, and `soro run`.
//!
//! Precedence is **most-restrictive matching rule wins** (`deny > ask > allow`), so a broad
//! `allow` rule can never weaken a specific `deny` or `ask` rule.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Action taken by a declarative `[policy]` rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyActionKind {
    Allow,
    Ask,
    Deny,
}

impl PolicyActionKind {
    fn rank(self) -> u8 {
        match self {
            PolicyActionKind::Allow => 1,
            PolicyActionKind::Ask => 2,
            PolicyActionKind::Deny => 3,
        }
    }
}

/// Top-level `[policy]` configuration table in `soro.toml`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PolicyConfig {
    /// Optional fallback action when no rule matches (`allow`, `ask`, or `deny`).
    /// When unset, callers keep their built-in safety defaults.
    #[serde(default)]
    pub default_action: Option<PolicyActionKind>,
    /// Rules (`[[policy.rule]]`); evaluated with most-restrictive-wins (`deny > ask > allow`).
    #[serde(default, rename = "rule")]
    pub rules: Vec<PolicyRule>,
}

/// One `[[policy.rule]]` entry matching tool, server/harness, arguments, or paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Exact name or wildcard pattern (`*`, `?`) matched against the tool name.
    pub tool: String,
    /// Optional server or harness wildcard matched when a server/harness is supplied.
    #[serde(default)]
    pub server: Option<String>,
    pub action: PolicyActionKind,
    /// Optional patterns matched against serialized args or string argument values.
    #[serde(default)]
    pub arg_patterns: Vec<String>,
    /// Optional patterns matched against lexically normalized path arguments or `cwd`.
    #[serde(default)]
    pub path_patterns: Vec<String>,
    /// Human-readable rationale surfaced on Ask/Deny decisions.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Outcome of evaluating `PolicyConfig` against one tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    Default,
    Allow {
        rule_index: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Ask {
        rule_index: usize,
        reason: String,
    },
    Deny {
        rule_index: usize,
        reason: String,
    },
}

/// Single event replayed during `soro policy test`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyFinding {
    pub line: usize,
    pub tool: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Aggregate summary produced by `soro policy test`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PolicyTestReport {
    pub evaluated: usize,
    pub allowed: usize,
    pub asked: usize,
    pub denied: usize,
    pub defaulted: usize,
    pub findings: Vec<PolicyFinding>,
}

impl PolicyConfig {
    /// Evaluate `[policy]` rules using most-restrictive-wins (`deny > ask > allow`),
    /// then fall back to `default_action` (or `PolicyDecision::Default`).
    pub fn evaluate(
        &self,
        server: Option<&str>,
        tool: &str,
        args: &Value,
        cwd: Option<&str>,
    ) -> PolicyDecision {
        let inferred_server = server.or_else(|| tool.split_once("__").map(|(s, _)| s));
        let mut best: Option<(u8, usize, &PolicyRule)> = None;

        for (idx, rule) in self.rules.iter().enumerate() {
            if !rule.matches(inferred_server, tool, args, cwd) {
                continue;
            }
            let r = rule.action.rank();
            if best.is_none_or(|(best_r, _, _)| r > best_r) {
                best = Some((r, idx, rule));
                if r == PolicyActionKind::Deny.rank() {
                    break;
                }
            }
        }

        if let Some((_, idx, rule)) = best {
            return match rule.action {
                PolicyActionKind::Allow => PolicyDecision::Allow {
                    rule_index: idx,
                    reason: rule.reason.clone(),
                },
                PolicyActionKind::Ask => PolicyDecision::Ask {
                    rule_index: idx,
                    reason: rule
                        .reason
                        .clone()
                        .unwrap_or_else(|| format!("policy rule #{idx} requires confirmation for `{tool}`")),
                },
                PolicyActionKind::Deny => PolicyDecision::Deny {
                    rule_index: idx,
                    reason: rule
                        .reason
                        .clone()
                        .unwrap_or_else(|| format!("blocked by policy rule #{idx} for `{tool}`")),
                },
            };
        }

        match self.default_action {
            Some(PolicyActionKind::Allow) => PolicyDecision::Allow {
                rule_index: usize::MAX,
                reason: Some("policy default_action = allow".into()),
            },
            Some(PolicyActionKind::Ask) => PolicyDecision::Ask {
                rule_index: usize::MAX,
                reason: format!("policy default_action = ask for `{tool}`"),
            },
            Some(PolicyActionKind::Deny) => PolicyDecision::Deny {
                rule_index: usize::MAX,
                reason: format!("blocked by policy default_action = deny for `{tool}`"),
            },
            None => PolicyDecision::Default,
        }
    }

    /// Replay a JSONL trace file (`.soro/trace.jsonl`) through the active `[policy]` rules.
    pub fn replay_trace(&self, path: &Path) -> Result<PolicyTestReport> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading trace {}", path.display()))?;
        let mut report = PolicyTestReport::default();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .with_context(|| format!("parsing trace line {}", idx + 1))?;
            let Some(tool) = extract_tool_name(&val) else {
                continue;
            };
            let server = val
                .get("server")
                .or_else(|| val.get("harness"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let args = val.get("args").unwrap_or(&Value::Null);
            let cwd = val.get("cwd").and_then(|v| v.as_str());

            let decision = self.evaluate(server.as_deref(), &tool, args, cwd);
            report.evaluated += 1;
            let (outcome, rule_index, reason) = match decision {
                PolicyDecision::Allow { rule_index, reason } => {
                    report.allowed += 1;
                    ("allow".to_string(), norm_rule_idx(rule_index), reason)
                }
                PolicyDecision::Ask { rule_index, reason } => {
                    report.asked += 1;
                    ("ask".to_string(), norm_rule_idx(rule_index), Some(reason))
                }
                PolicyDecision::Deny { rule_index, reason } => {
                    report.denied += 1;
                    ("deny".to_string(), norm_rule_idx(rule_index), Some(reason))
                }
                PolicyDecision::Default => {
                    report.defaulted += 1;
                    ("default".to_string(), None, None)
                }
            };
            report.findings.push(PolicyFinding {
                line: idx + 1,
                tool,
                server,
                outcome,
                rule_index,
                reason,
            });
        }
        Ok(report)
    }
}

fn norm_rule_idx(idx: usize) -> Option<usize> {
    if idx == usize::MAX { None } else { Some(idx) }
}

fn extract_tool_name(val: &Value) -> Option<String> {
    if let Some(ev) = val.get("event").and_then(|v| v.as_str()) {
        if matches!(ev, "proxy_start" | "lock_updated" | "lock_verified") {
            return None;
        }
    }
    val.get("tool")
        .or_else(|| val.get("tool_name"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

impl PolicyRule {
    fn matches(&self, server: Option<&str>, tool: &str, args: &Value, cwd: Option<&str>) -> bool {
        if !matches_tool_pattern(&self.tool, tool) {
            return false;
        }
        if let Some(srv_pat) = &self.server {
            let Some(actual_srv) = server else {
                return false;
            };
            if !wildcard_match(srv_pat, actual_srv) {
                return false;
            }
        }
        if !self.arg_patterns.is_empty() {
            let haystacks = collect_arg_haystacks(args);
            let matched = self.arg_patterns.iter().any(|pat| {
                haystacks.iter().any(|h| matches_pattern_or_substring(pat, h))
            });
            if !matched {
                return false;
            }
        }
        if !self.path_patterns.is_empty() {
            let paths: Vec<String> = collect_path_candidates(args, cwd)
                .into_iter()
                .map(|p| normalize_path_lexical(&p))
                .collect();
            let matched = self.path_patterns.iter().any(|pat| {
                let norm_pat = normalize_path_lexical(pat);
                paths.iter().any(|p| match_normalized_path(&norm_pat, p))
            });
            if !matched {
                return false;
            }
        }
        true
    }
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Normalize separators (`\` -> `/`), lowercase Windows drive letters (`C:` -> `c:`),
/// and collapse `.` and `..` segments lexically so traversal strings cannot evade `path_patterns`.
pub fn normalize_path_lexical(raw: &str) -> String {
    let slashed = raw.replace('\\', "/");
    let mut rest = slashed.as_str();
    let mut prefix = String::new();
    let mut anchored = false;

    if has_windows_drive_prefix(rest) {
        let drive = (rest.as_bytes()[0] as char).to_ascii_lowercase();
        prefix = format!("{drive}:");
        rest = &rest[2..];
        if rest.starts_with('/') {
            anchored = true;
            rest = rest.trim_start_matches('/');
        }
    } else if rest.starts_with('/') {
        anchored = true;
        rest = rest.trim_start_matches('/');
    }

    let mut stack: Vec<&str> = Vec::new();
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(top) = stack.last() {
                    if *top != ".." {
                        stack.pop();
                    } else if !anchored {
                        stack.push("..");
                    }
                } else if !anchored {
                    stack.push("..");
                }
            }
            other => stack.push(other),
        }
    }

    let mut out = prefix;
    if anchored {
        out.push('/');
    }
    out.push_str(&stack.join("/"));
    if out.is_empty() && anchored {
        "/".to_string()
    } else if out.is_empty() {
        ".".to_string()
    } else {
        out
    }
}

fn match_normalized_path(norm_pat: &str, norm_path: &str) -> bool {
    let case_fold = cfg!(windows) || has_windows_drive_prefix(norm_pat) || has_windows_drive_prefix(norm_path);
    if case_fold {
        matches_pattern_or_substring(&norm_pat.to_ascii_lowercase(), &norm_path.to_ascii_lowercase())
    } else {
        matches_pattern_or_substring(norm_pat, norm_path)
    }
}

fn matches_tool_pattern(pattern: &str, tool: &str) -> bool {
    if wildcard_match(pattern, tool) {
        return true;
    }
    if !pattern.contains("__") {
        if let Some((_, short_name)) = tool.split_once("__") {
            return wildcard_match(pattern, short_name);
        }
    }
    false
}

/// Glob matching supporting `*` and `?` wildcards.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn matches_pattern_or_substring(pattern: &str, text: &str) -> bool {
    if pattern.contains('*') || pattern.contains('?') {
        wildcard_match(pattern, text)
    } else {
        text.contains(pattern)
    }
}

fn collect_arg_haystacks(args: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Array(arr) => arr.iter().for_each(|x| walk(x, out)),
            Value::Object(map) => map.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(args, &mut out);
    if !args.is_null() {
        out.push(args.to_string());
    }
    out
}

fn collect_path_candidates(args: &Value, cwd: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    const PATH_KEYS: &[&str] = &[
        "path",
        "file_path",
        "target_path",
        "destination",
        "dest",
        "source",
        "src",
        "dir",
        "directory",
        "cwd",
    ];
    if let Value::Object(map) = args {
        for key in PATH_KEYS {
            if let Some(Value::String(s)) = map.get(*key) {
                out.push(s.clone());
            }
        }
    }
    if let Some(c) = cwd {
        out.push(c.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn most_restrictive_rule_wins_deny_over_broad_allow() {
        let cfg = PolicyConfig {
            default_action: Some(PolicyActionKind::Ask),
            rules: vec![
                // Broad allow listed FIRST must NOT override a later deny on secrets/.env!
                PolicyRule {
                    tool: "fs__*".into(),
                    server: None,
                    action: PolicyActionKind::Allow,
                    arg_patterns: vec![],
                    path_patterns: vec![],
                    reason: Some("allow fs generally".into()),
                },
                PolicyRule {
                    tool: "*write*".into(),
                    server: None,
                    action: PolicyActionKind::Deny,
                    arg_patterns: vec![],
                    path_patterns: vec!["*.env".into(), "*/secrets/*".into()],
                    reason: Some("secret file protected".into()),
                },
                PolicyRule {
                    tool: "fs__list_dir".into(),
                    server: None,
                    action: PolicyActionKind::Ask,
                    arg_patterns: vec![],
                    path_patterns: vec![],
                    reason: Some("confirm dir listings".into()),
                },
            ],
        };

        // Even with broad fs__* allow at index 0, write to .env MUST be denied!
        assert!(matches!(
            cfg.evaluate(None, "fs__write_file", &json!({"path": "/app/.env"}), None),
            PolicyDecision::Deny { rule_index: 1, .. }
        ));
        // Ask wins over Allow too!
        assert!(matches!(
            cfg.evaluate(None, "fs__list_dir", &json!({}), None),
            PolicyDecision::Ask { rule_index: 2, .. }
        ));
        // Ordinary fs__read_file uses the allow rule.
        assert!(matches!(
            cfg.evaluate(None, "fs__read_file", &json!({"path": "/app/README.md"}), None),
            PolicyDecision::Allow { rule_index: 0, .. }
        ));
        // Unmatched hits default_action.
        assert!(matches!(
            cfg.evaluate(None, "unknown__tool", &json!({}), None),
            PolicyDecision::Ask { rule_index: usize::MAX, .. }
        ));
    }

    #[test]
    fn lexical_path_normalization_blocks_traversal_and_windows_case_bypasses() {
        assert_eq!(normalize_path_lexical("./safe/../.env"), ".env");
        assert_eq!(normalize_path_lexical(r"C:\repo\..\secrets\key.txt"), "c:/secrets/key.txt");

        let cfg = PolicyConfig {
            default_action: None,
            rules: vec![PolicyRule {
                tool: "fs__*".into(),
                server: None,
                action: PolicyActionKind::Deny,
                arg_patterns: vec![],
                path_patterns: vec!["*.env".into(), "*secrets/*".into(), r"c:\users\alice\*".into()],
                reason: Some("protected path".into()),
            }],
        };

        assert!(matches!(
            cfg.evaluate(None, "fs__write_file", &json!({"path": "./safe/../.env"}), None),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            cfg.evaluate(None, "fs__read_file", &json!({"path": r"C:\repo\..\secrets\token.txt"}), None),
            PolicyDecision::Deny { .. }
        ));
        assert!(matches!(
            cfg.evaluate(None, "fs__read_file", &json!({"path": r"C:\Users\ALICE\notes.txt"}), None),
            PolicyDecision::Deny { .. }
        ));
    }

    #[test]
    fn replay_trace_counts_outcomes() {
        let dir = std::env::temp_dir().join(format!("soro-policy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let trace = dir.join("trace.jsonl");
        std::fs::write(
            &trace,
            concat!(
                "{\"event\":\"proxy_start\",\"servers\":1}\n",
                "{\"event\":\"call_start\",\"tool\":\"fs__read_file\",\"args\":{\"path\":\"a.txt\"}}\n",
                "{\"event\":\"call_start\",\"tool\":\"fs__write_file\",\"args\":{\"path\":\".env\"}}\n",
            ),
        )
        .unwrap();

        let cfg = PolicyConfig {
            default_action: None,
            rules: vec![
                PolicyRule {
                    tool: "*__read_*".into(),
                    server: None,
                    action: PolicyActionKind::Allow,
                    arg_patterns: vec![],
                    path_patterns: vec![],
                    reason: None,
                },
                PolicyRule {
                    tool: "*__write_*".into(),
                    server: None,
                    action: PolicyActionKind::Deny,
                    arg_patterns: vec![],
                    path_patterns: vec!["*.env".into()],
                    reason: Some("no env writes".into()),
                },
            ],
        };
        let rep = cfg.replay_trace(&trace).unwrap();
        assert_eq!(rep.evaluated, 2);
        assert_eq!(rep.allowed, 1);
        assert_eq!(rep.denied, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
