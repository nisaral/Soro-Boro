//! `soro run` R1: a bounded, resumable single-model agent loop.
//!
//! - Any OpenAI-compatible model with tool calling ([`llm::chat_with_retry`], retrying transient 429/5xx).
//! - Each step offers only a shortlist of tools for the current sub-goal (MiniLM/BM25 via soro-route),
//!   plus tools already used in this run, instead of the whole catalog.
//! - Every tool call goes through the gateway in-process ([`ProxyState::call`]): soro.lock, guard
//!   (duplicate mutations, no-progress reads, budget), `[policy]`, WAL, trace.
//! - Optional `[run.verify]` read-back verification after mutating calls.
//! - Hash-chained JSONL run log supporting `--resume <RUN_ID>` across crashes with zero duplicate writes.
//!
//! Privacy note: unlike `.soro/wal.jsonl` (which never stores raw tool arguments and defaults to
//! hashing results), `.soro/runs/<id>.jsonl` persists full messages, tool arguments, and outputs so
//! `--resume` can replay interrupted runs. Pass `--ephemeral` (`--no-save-run`) to disable disk run logs.

pub mod llm;

pub mod cite;
pub mod terminal;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use soro_core::{PolicyDecision, SideEffect};
use soro_mcp::proxy::ProxyState;
use soro_route::engine::LlmConfig;
use soro_route::router::{router_config, Router};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactConfig {
    /// Compact older middle turns once conversation size reaches this many characters (0 disables).
    #[serde(default = "d_compact_trigger")]
    pub trigger_chars: usize,
    /// Number of recent messages to preserve verbatim.
    #[serde(default = "d_compact_keep")]
    pub keep_recent: usize,
    /// Optional cheap model used to summarise compacted turns; falls back to extractive summary.
    #[serde(default)]
    pub model: Option<LlmConfig>,
}
fn d_compact_trigger() -> usize {
    24_000
}
fn d_compact_keep() -> usize {
    6
}
impl Default for CompactConfig {
    fn default() -> Self {
        Self {
            trigger_chars: d_compact_trigger(),
            keep_recent: d_compact_keep(),
            model: None,
        }
    }
}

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
    /// Retries for transient HTTP 429 / 5xx / transport errors.
    #[serde(default = "d_retries")]
    pub max_retries: u32,
    /// Initial exponential backoff delay in milliseconds.
    #[serde(default = "d_backoff_ms")]
    pub retry_backoff_ms: u64,
    pub model: LlmConfig,
    #[serde(default)]
    pub system_prompt: Option<String>,
    /// Optional read-back verification map (`[run.verify]`): mutating_tool -> read_tool.
    #[serde(default)]
    pub verify: BTreeMap<String, String>,
    /// Harness mechanisms (`[run.mechanisms]`), each switchable so a harness-evolution loop can
    /// ablate or add them one at a time. Safety (gate, guard, lock, WAL) is never a mechanism.
    #[serde(default)]
    pub mechanisms: Mechanisms,
    /// Per-step summarising compaction (`[run.compact]`).
    #[serde(default)]
    pub compact: CompactConfig,
    /// Terminal mode (`soro run --terminal`, `[run.terminal]`).
    #[serde(default)]
    pub terminal: terminal::TerminalConfig,
    /// Document tasks: citation grounding against a corpus (`[run.documents]`).
    #[serde(default)]
    pub documents: cite::DocumentsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Mechanisms {
    /// Feed provider-rejected malformed tool calls back to the model with the tool's parameters.
    pub bad_call_recovery: bool,
    /// Warn, then stop, when different calls keep failing with the same upstream error.
    pub same_error_stop: bool,
    /// Add each task clause's own top tools to the shortlist (multi-server tasks).
    pub clause_shortlist: bool,
    /// Offer `soro_find_tools` (catalog search) at every step.
    pub find_tools: bool,
    /// Nudge once when the model returns an empty turn.
    pub empty_nudge: bool,
    /// Repair malformed tool-call JSON locally (code fences, trailing commas, single quotes,
    /// Python literals) instead of bouncing it back to the model. Off until promoted.
    pub json_repair: bool,
    /// Mark tool errors that come from the environment (permissions, a server refusing the
    /// operation) so the model stops retrying them. Off until promoted.
    pub env_error_hint: bool,
    /// Before accepting "done", check that files the task asked to create exist; nudge once if not.
    pub deliverable_check: bool,
    /// Read provider rate-limit headers and wait before a request that would exceed them.
    pub rate_pacing: bool,
    /// If a file the task asked for is still missing at the end, write it at the exact requested path
    /// from what the run produced (a file it wrote under another name, or its final answer). The write
    /// goes through the normal gate and approval like any other. Off until promoted.
    pub deliverable_landing: bool,
    /// Treat a cycle of calls (A, B, A, B, ...) like a repeated call: warn, then stop. Off until promoted.
    pub loop_break: bool,
}

impl Default for Mechanisms {
    fn default() -> Self {
        Self {
            bad_call_recovery: true,
            same_error_stop: true,
            clause_shortlist: true,
            find_tools: true,
            empty_nudge: true,
            json_repair: false,
            env_error_hint: false,
            deliverable_check: false,
            rate_pacing: false,
            deliverable_landing: false,
            loop_break: false,
        }
    }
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
fn d_retries() -> u32 {
    3
}
fn d_backoff_ms() -> u64 {
    500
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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    pub verifications: Vec<Value>,
    pub resumed_from: Option<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub log: Option<PathBuf>,
}

struct RunLog {
    f: Option<std::fs::File>,
    seq: u64,
    prev_hash: String,
}

impl RunLog {
    fn disabled() -> Self {
        Self { f: None, seq: 0, prev_hash: String::new() }
    }

    fn open_new(path: &Path) -> Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
            }
        }
        let f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self {
            f: Some(f),
            seq: 0,
            prev_hash: "0".repeat(64),
        })
    }

    fn open_existing(path: &Path, seq: u64, prev_hash: String) -> Result<Self> {
        Ok(Self {
            f: Some(std::fs::OpenOptions::new().create(true).append(true).open(path)?),
            seq,
            prev_hash,
        })
    }

    fn ev(&mut self, kind: &str, mut v: Value) {
        let Some(file) = self.f.as_mut() else {
            return;
        };
        if let Value::Object(m) = &mut v {
            m.insert("seq".into(), self.seq.into());
            m.insert("event".into(), kind.into());
            m.insert("ts_ms".into(), soro_core::wal::now_ms().into());
            m.insert("prev_hash".into(), self.prev_hash.clone().into());
            let hash = compute_run_record_hash(&Value::Object(m.clone()));
            m.insert("hash".into(), hash.clone().into());
            self.seq += 1;
            self.prev_hash = hash;
            let _ = writeln!(file, "{}", Value::Object(m.clone()));
            let _ = file.flush();
        }
    }
}

fn compute_run_record_hash(v: &Value) -> String {
    let mut clone = v.clone();
    if let Value::Object(m) = &mut clone {
        m.remove("hash");
    }
    soro_core::tool::sha256_hex(soro_core::tool::canonical(&clone).to_string().as_bytes())
}

/// Verify hash chain integrity of a `.soro/runs/<id>.jsonl` log. Returns number of verified records.
pub fn verify_run_log(path: &Path) -> Result<usize> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut expected_prev = "0".repeat(64);
    let mut expected_seq = 0u64;
    let mut count = 0usize;
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(trimmed)
            .with_context(|| format!("corrupt JSON in run log line {}", idx + 1))?;
        let seq = v.get("seq").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("missing seq at line {}", idx + 1))?;
        let prev = v.get("prev_hash").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("missing prev_hash at line {}", idx + 1))?;
        let hash = v.get("hash").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("missing hash at line {}", idx + 1))?;
        if seq != expected_seq {
            bail!("run log line {}: expected seq {expected_seq}, got {seq}", idx + 1);
        }
        if prev != expected_prev {
            bail!("run log line {}: prev_hash mismatch", idx + 1);
        }
        let actual = compute_run_record_hash(&v);
        if hash != actual {
            bail!("run log line {}: hash mismatch (tampered record)", idx + 1);
        }
        expected_prev = hash.to_string();
        expected_seq += 1;
        count += 1;
    }
    Ok(count)
}

const DEFAULT_SYSTEM: &str = "You are an agent that completes the user's task using the tools provided. \
Work step by step: call a tool when you need information or need to act, read its result, then continue. \
Tools that change things may be paused for the user's confirmation; if a call is declined or blocked, do not \
retry it with tweaked arguments: continue without it or explain. When the task is complete, reply with a short \
final answer and no tool calls.";

/// Built-in harness tool that searches the whole catalog (never forwarded upstream).
const FIND_TOOLS: &str = "soro_find_tools";

/// Best-effort local repair of a model's malformed tool-call arguments. Returns an object or None.
fn repair_json(raw: &str) -> Option<Value> {
    let mut s = raw.trim().to_string();
    // Code fences: ```json { ... } ```
    if s.starts_with("```") {
        s = s.trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim().to_string();
    }
    // Keep only the outermost object.
    let (a, b) = (s.find('{')?, s.rfind('}')?);
    if b <= a {
        return None;
    }
    s = s[a..=b].to_string();
    let try_parse = |t: &str| serde_json::from_str::<Value>(t).ok().filter(Value::is_object);
    if let Some(v) = try_parse(&s) {
        return Some(v);
    }
    // Trailing commas before } or ].
    let mut out = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == ',' {
            let next = chars[i + 1..].iter().find(|x| !x.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                continue;
            }
        }
        out.push(*c);
    }
    if let Some(v) = try_parse(&out) {
        return Some(v);
    }
    // Raw control characters and invalid escapes inside strings: the usual breakage when a model puts
    // a multi-line file (heredoc, source code with backslashes) into a JSON string argument.
    let fixed = fix_string_escapes(&out);
    if let Some(v) = try_parse(&fixed) {
        return Some(v);
    }
    // Unbalanced structure, e.g. `..."PATCH"]}"}` (a stray `]` and a dangling `"`).
    if let Some(v) = try_parse(&balance_brackets(&fixed)) {
        return Some(v);
    }
    // Python-style literals and single quotes (only when there are no double quotes to confuse).
    let mut py = out.replace(": True", ": true").replace(": False", ": false").replace(": None", ": null");
    if !py.contains('"') {
        py = py.replace('\'', "\"");
    }
    try_parse(&py)
}

/// Outside strings: drop closers that match no opener, drop an unterminated string at the end (a
/// dangling quote), and close whatever is still open.
fn balance_brackets(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut stack: Vec<char> = Vec::new();
    let (mut in_str, mut esc) = (false, false);
    let mut str_start = 0usize; // byte offset in `out` where the current string began
    for &c in &chars {
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_str = true;
                str_start = out.len();
                out.push(c);
            }
            '{' | '[' => {
                stack.push(c);
                out.push(c);
            }
            '}' | ']' => {
                let want = if c == '}' { '{' } else { '[' };
                if stack.last() == Some(&want) {
                    stack.pop();
                    out.push(c);
                }
            }
            c => out.push(c),
        }
    }
    if in_str {
        out.truncate(str_start);
        while out.ends_with(|c: char| c.is_whitespace() || c == ',' || c == ':') {
            out.pop();
        }
    }
    for open in stack.into_iter().rev() {
        out.push(if open == '{' { '}' } else { ']' });
    }
    out
}

/// Inside JSON strings: escape raw newlines/tabs/CRs, and double a backslash that does not start a
/// valid JSON escape (`\(` -> `\\(`). Outside strings nothing changes.
fn fix_string_escapes(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    // A string with raw newlines/tabs was clearly written without JSON escaping, so its backslashes
    // are literal (Coq `\/`, printf `\n`): keep them all, except an escaped quote.
    let mut raw_mode = false;
    {
        let (mut in_s, mut esc) = (false, false);
        for &c in &chars {
            if in_s && !esc && (c == '\n' || c == '\t' || c == '\r') {
                raw_mode = true;
                break;
            }
            if esc {
                esc = false;
            } else if c == '\\' && in_s {
                esc = true;
            } else if c == '"' {
                in_s = !in_s;
            }
        }
    }
    let valid_escapes = if raw_mode { "\"" } else { "\"\\/bfnrtu" };
    let mut out = String::with_capacity(s.len() + 16);
    let mut in_str = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if !in_str {
            if c == '"' {
                in_str = true;
            }
            out.push(c);
        } else {
            match c {
                '\\' => {
                    let next = chars.get(i + 1).copied();
                    match next {
                        Some(n) if valid_escapes.contains(n) => {
                            out.push('\\');
                            out.push(n);
                            i += 1;
                        }
                        _ => out.push_str("\\\\"),
                    }
                }
                '"' => {
                    in_str = false;
                    out.push('"');
                }
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        }
        i += 1;
    }
    out
}

/// Tool errors caused by the environment rather than the model's arguments.
fn is_env_error(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "refusing to write",
        "permission denied",
        "eacces",
        "eperm",
        "access is denied",
        "read-only file system",
        "replaced while it was being opened",
        "resource busy",
        "disk full",
        "no space left",
    ]
    .iter()
    .any(|p| t.contains(p))
}

/// Absolute file paths a task asks to produce ("write ... into /x/y.txt", "create ... /x/y.txt").
/// Content to land at a missing deliverable `target`: the newest file this run wrote with the same
/// extension (or the same file name), else a substantial final answer. Pure, for testing.
fn landing_content<'a>(target: &str, written: &'a [(String, String, String)], answer: &'a str) -> Option<&'a str> {
    let p = std::path::Path::new(target);
    let (ext, fname) = (p.extension(), p.file_name());
    written
        .iter()
        .rev()
        .find(|(_, path, _)| {
            let q = std::path::Path::new(path);
            path != target && (q.file_name() == fname || (ext.is_some() && q.extension() == ext))
        })
        .map(|(_, _, c)| c.as_str())
        .or_else(|| (answer.trim().len() >= 200).then_some(answer))
}

/// True if `sig` already occurs twice in the recent window (an A, B, A, B, A cycle).
fn in_cycle(window: &std::collections::VecDeque<String>, sig: &str) -> bool {
    window.iter().filter(|s| s.as_str() == sig).count() >= 2
}

fn task_deliverables(task: &str) -> Vec<String> {
    let lower = task.to_ascii_lowercase();
    if !["write", "create", "save", "copy", "into"].iter().any(|w| lower.contains(w)) {
        return Vec::new();
    }
    let words: Vec<&str> = task.split_whitespace().collect();
    let mut out = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let p = w.trim_matches(|c: char| matches!(c, ',' | '.' | ';' | ':' | '\'' | '"' | '(' | ')' | '`'));
        let path = std::path::Path::new(p);
        let prev = if i > 0 { words[i - 1].to_ascii_lowercase() } else { String::new() };
        let target_word = matches!(prev.as_str(), "into" | "file" | "to" | "as" | "create" | "write");
        if target_word && path.is_absolute() && path.extension().is_some() && !out.contains(&p.to_string()) {
            out.push(p.to_string());
        }
    }
    out
}

#[cfg(test)]
mod mechanism_tests {
    use super::*;

    #[test]
    fn repairs_common_malformed_json() {
        assert_eq!(repair_json("```json\n{\"a\": 1}\n```"), Some(json!({"a": 1})));
        assert_eq!(repair_json("{\"a\": 1, \"b\": [1, 2,],}"), Some(json!({"a": 1, "b": [1, 2]})));
        assert_eq!(repair_json("{'path': 'x.txt', 'ok': True}"), Some(json!({"path": "x.txt", "ok": true})));
        assert_eq!(repair_json("Sure! {\"q\": \"x\"} hope that helps"), Some(json!({"q": "x"})));
        assert_eq!(repair_json("not json"), None);
    }

    #[test]
    fn classifies_env_errors() {
        assert!(is_env_error("Refusing to write: C:/x/b.txt was replaced while it was being opened"));
        assert!(is_env_error("Error: EACCES: permission denied, open '/etc/x'"));
        assert!(!is_env_error("Error: ENOENT: no such file or directory"));
        assert!(!is_env_error("Invalid arguments: missing 'path'"));
    }

    #[test]
    fn landing_picks_same_extension_write_then_long_answer() {
        let w = vec![("fs__write_file".to_string(), "/w/out/draft.md".to_string(), "MEMO".to_string())];
        assert_eq!(landing_content("/w/out/memo.md", &w, ""), Some("MEMO"));
        assert_eq!(landing_content("/w/out/memo.txt", &w, "short"), None);
        let long = "x".repeat(250);
        assert_eq!(landing_content("/w/out/memo.txt", &w, &long), Some(long.as_str()));
        assert_eq!(landing_content("/w/out/draft.md", &w, ""), None); // already the target
    }

    #[test]
    fn detects_call_cycles() {
        let mut win = std::collections::VecDeque::new();
        for s in ["a", "b", "a", "b"] {
            win.push_back(s.to_string());
        }
        assert!(in_cycle(&win, "a"));
        assert!(!in_cycle(&win, "c"));
    }

    #[test]
    fn repairs_raw_newlines_and_invalid_escapes_in_strings() {
        // A heredoc with real newlines and Coq's `\/` and an invalid `\(` inside a JSON string.
        let raw = "{\"command\": \"cat > p.v <<'EOF'\nTheorem t : A \\/ B.\nProof. intros \\(x). Qed.\nEOF\"}";
        assert!(serde_json::from_str::<Value>(raw).is_err());
        let v = repair_json(raw).unwrap();
        // Unescaped writer: backslashes stay literal, so Coq's `\/` survives.
        assert_eq!(v["command"].as_str().unwrap(), "cat > p.v <<'EOF'\nTheorem t : A \\/ B.\nProof. intros \\(x). Qed.\nEOF");
        // Properly escaped strings with only an invalid escape: just that escape is fixed.
        let v = repair_json(r#"{"command": "printf 'a\nb' && echo \(ok"}"#).unwrap();
        assert_eq!(v["command"].as_str().unwrap(), "printf 'a\nb' && echo \\(ok");
    }

    #[test]
    fn salvages_rejected_generations() {
        let harmony = "<|channel|>commentary to=functions.shell <|constrain|>json<|message|>{\"command\":\"echo a\nb\"}";
        let (n, a) = crate::llm::salvage_call(harmony, "shell", repair_json).unwrap();
        assert_eq!((n.as_str(), a["command"].as_str().unwrap()), ("shell", "echo a\nb"));
        let wrapped = r#"{"name": "read_obs", "arguments": "{\"id\": \"c003\"}"}"#;
        let (n, a) = crate::llm::salvage_call(wrapped, "shell", repair_json).unwrap();
        assert_eq!((n.as_str(), a["id"].as_str().unwrap()), ("read_obs", "c003"));
        assert!(crate::llm::salvage_call("no json here", "shell", repair_json).is_none());
        // The real Groq failed_generation from TB2 prove-plus-comm: stray `]` and dangling `"`.
        let groq = "{\"name\": \"shell\", \"arguments\": {\"command\":\"apply_patch <<'PATCH'\\n*** Begin Patch\\n*** End Patch\\nPATCH\"]}\"}";
        let (n, a) = crate::llm::salvage_call(groq, "shell", repair_json).unwrap();
        assert_eq!(n, "shell");
        assert_eq!(a["command"].as_str().unwrap(), "apply_patch <<'PATCH'\n*** Begin Patch\n*** End Patch\nPATCH");
    }

    #[test]
    fn finds_task_deliverables() {
        let abs = if cfg!(windows) { "C:/w/sum.txt" } else { "/w/sum.txt" };
        let t = format!("Add 17 and 25, then write just the result into {abs}.");
        assert_eq!(task_deliverables(&t), vec![abs.to_string()]);
        assert!(task_deliverables("How many files are in /w/notes? Answer with the number.").is_empty());
    }
}

/// Split a task into clauses for multi-intent shortlisting ("Read X, then store Y" -> 2 clauses).
fn task_clauses(task: &str) -> Vec<String> {
    let mut s = task.replace(", then ", "\n").replace(" and then ", "\n").replace("; ", "\n");
    for sep in [". ", ", and ", " then "] {
        s = s.replace(sep, "\n");
    }
    s.lines().map(str::trim).filter(|c| c.split_whitespace().count() >= 2).map(str::to_string).collect()
}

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

fn build_verify_args(router: &Router, verify_tool: &str, orig_args: &Value) -> Value {
    let Some(orig_obj) = orig_args.as_object() else {
        return json!({});
    };
    let Some(vtool) = router.tool(verify_tool) else {
        return json!({});
    };
    let Some(props) = vtool.card.input_schema.get("properties").and_then(Value::as_object) else {
        return orig_args.clone();
    };
    let mut out = serde_json::Map::new();
    for (k, _) in props {
        if let Some(val) = orig_obj.get(k) {
            out.insert(k.clone(), val.clone());
        }
    }
    if out.is_empty() {
        // Common fallback when write took `path`/`file_path`/`target_path` and verify expects one of them.
        if let Some(first_prop) = props.keys().next() {
            for candidate in ["path", "file_path", "target_path", "key", "id", "name"] {
                if let Some(val) = orig_obj.get(candidate) {
                    out.insert(first_prop.clone(), val.clone());
                    break;
                }
            }
        }
    }
    Value::Object(out)
}

async fn execute_single_call(
    state: &ProxyState,
    router: &Router,
    cfg: &RunConfig,
    approval: &Approval,
    call_name: &str,
    args: Value,
    used: &mut BTreeSet<String>,
    rep: &mut RunReport,
    log: &mut RunLog,
    repeats: &mut u32,
    upstream_error: &mut bool,
) -> String {
    match router.tool(call_name) {
        None => format!("soro: unknown tool `{call_name}`. Use one of the tools offered."),
        Some(t) => {
            let writes = t.effect != SideEffect::Read;
            let policy_dec = state.policy().evaluate(None, call_name, &args, None);

            if let PolicyDecision::Deny { reason, .. } = policy_dec {
                log.ev("gate", json!({"tool": call_name, "decision": "policy_deny", "reason": reason}));
                return format!("soro: `{call_name}` denied by [policy]: {reason}. Do not retry it.");
            }

            let policy_forces_ask = matches!(policy_dec, PolicyDecision::Ask { .. });
            let policy_allows = matches!(policy_dec, PolicyDecision::Allow { .. });
            let requires_approval = writes || policy_forces_ask;

            let approved = !requires_approval
                || approval.yes_all
                || approval.yes_for.iter().any(|y| y == call_name)
                || (policy_allows && !approval.plan_only);

            if writes && approval.plan_only {
                rep.writes_proposed.push(json!({"tool": call_name, "arguments": args}));
                log.ev("gate", json!({"tool": call_name, "decision": "proposed"}));
                return format!(
                    "soro: plan-only mode, `{call_name}` was NOT run. It is recorded as a proposed action for the user. \
                     Continue with read-only steps or finish."
                );
            }
            if requires_approval && !approved && !(approval.interactive && ask_user(call_name, &args)) {
                rep.writes_declined.push(call_name.to_string());
                log.ev("gate", json!({"tool": call_name, "decision": "declined"}));
                return format!(
                    "soro: the user did not approve `{call_name}`; it was NOT run. Do not retry it; continue without it \
                     or explain what you would need."
                );
            }

            if requires_approval {
                log.ev("gate", json!({"tool": call_name, "decision": "approved"}));
            }
            used.insert(call_name.to_string());
            match state.call_with_approval(call_name, args.clone(), approved).await {
                Ok(r) => {
                    let mut text = result_text(&r);
                    let ok = r.get("isError").and_then(Value::as_bool) != Some(true);
                    *upstream_error = !ok;
                    let guard_replay = r.pointer("/_meta/soro~1guard/replay").is_some();
                    if writes && ok && !guard_replay {
                        rep.writes_run.push(call_name.to_string());
                    }
                    log.ev(
                        "tool_result",
                        json!({"tool": call_name, "ok": ok, "chars": text.len(), "guard_replay": guard_replay}),
                    );
                    if text.contains("with identical arguments and nothing else changed") {
                        *repeats = (*repeats).max(2);
                    }

                    // `[run.verify]` read-back verification after successful fresh mutating call.
                    if writes && ok && !guard_replay {
                        if let Some(verify_tool) = cfg.verify.get(call_name) {
                            let vargs = build_verify_args(router, verify_tool, &args);
                            let (vok, vnote) = match state.call(verify_tool, vargs).await {
                                Ok(vr) => {
                                    let v_is_ok = vr.get("isError").and_then(Value::as_bool) != Some(true);
                                    let vtxt = cut(&result_text(&vr), 400);
                                    (v_is_ok, vtxt)
                                }
                                Err((_, vm)) => (false, format!("verify error: {vm}")),
                            };
                            let vrec = json!({
                                "tool": call_name,
                                "verify_tool": verify_tool,
                                "ok": vok,
                                "excerpt": vnote,
                            });
                            rep.verifications.push(vrec.clone());
                            log.ev("verify", vrec);
                            text.push_str(&format!("\n[soro verify `{verify_tool}` ok={vok}: {vnote}]"));
                        }
                    }

                    cut(&text, cfg.max_result_chars)
                }
                Err((_, m)) => format!("soro: {m}"),
            }
        }
    }
}

struct ResumedState {
    task: String,
    messages: Vec<Value>,
    used: BTreeSet<String>,
    steps: u32,
    tool_calls: u32,
    writes_run: Vec<String>,
    writes_declined: Vec<String>,
    writes_proposed: Vec<Value>,
    verifications: Vec<Value>,
    prompt_tokens: u64,
    completion_tokens: u64,
    last_goal: String,
    seq: u64,
    last_hash: String,
}

fn load_resumed_state(log_path: &Path) -> Result<ResumedState> {
    let n = verify_run_log(log_path)?;
    if n == 0 {
        bail!("cannot resume empty run log {}", log_path.display());
    }
    let raw = std::fs::read_to_string(log_path)?;
    let mut task = None;
    let mut messages = Vec::new();
    let mut used = BTreeSet::new();
    let mut steps = 0u32;
    let mut tool_calls = 0u32;
    let writes_run = Vec::new();
    let mut writes_declined = Vec::new();
    let mut writes_proposed = Vec::new();
    let mut verifications = Vec::new();
    let mut prompt_tokens = 0u64;
    let mut completion_tokens = 0u64;
    let mut last_goal = String::new();
    let mut last_hash = "0".repeat(64);
    let mut seq = 0u64;

    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line)?;
        seq = v.get("seq").and_then(Value::as_u64).unwrap_or(seq) + 1;
        if let Some(h) = v.get("hash").and_then(Value::as_str) {
            last_hash = h.to_string();
        }
        match v.get("event").and_then(Value::as_str) {
            Some("start") => {
                if let Some(t) = v.get("task").and_then(Value::as_str) {
                    task = Some(t.to_string());
                }
            }
            Some("msg") => {
                if let Some(m) = v.get("message") {
                    if m.get("role").and_then(Value::as_str) == Some("assistant") {
                        if let Some(c) = m.get("content").and_then(Value::as_str) {
                            if !c.is_empty() {
                                last_goal = c.to_string();
                            }
                        }
                    }
                    messages.push(m.clone());
                }
            }
            Some("step") => {
                steps = v.get("step").and_then(Value::as_u64).map(|x| x as u32).unwrap_or(steps + 1);
            }
            Some("usage") => {
                prompt_tokens += v.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                completion_tokens += v.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
            }
            Some("tool_result") => {
                tool_calls += 1;
                if let Some(t) = v.get("tool").and_then(Value::as_str) {
                    used.insert(t.to_string());
                }
            }
            Some("verify") => {
                verifications.push(v.clone());
            }
            Some("gate") => {
                if let Some(t) = v.get("tool").and_then(Value::as_str) {
                    used.insert(t.to_string());
                    match v.get("decision").and_then(Value::as_str) {
                        Some("declined") => writes_declined.push(t.to_string()),
                        Some("proposed") => writes_proposed.push(json!({"tool": t})),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ResumedState {
        task: task.ok_or_else(|| anyhow::anyhow!("missing start event in {}", log_path.display()))?,
        messages,
        used,
        steps,
        tool_calls,
        writes_run,
        writes_declined,
        writes_proposed,
        verifications,
        prompt_tokens,
        completion_tokens,
        last_goal,
        seq,
        last_hash,
    })
}

pub async fn run_task(
    state: Arc<ProxyState>,
    router_raw: Option<&Value>,
    cfg: RunConfig,
    approval: Approval,
    task: &str,
    runs_dir: &Path,
) -> Result<RunReport> {
    run_task_with_resume(state, router_raw, cfg, approval, task, runs_dir, None).await
}

pub async fn run_task_with_resume(
    state: Arc<ProxyState>,
    router_raw: Option<&Value>,
    cfg: RunConfig,
    approval: Approval,
    task: &str,
    runs_dir: &Path,
    resume: Option<&str>,
) -> Result<RunReport> {
    run_task_with_options(state, router_raw, cfg, approval, task, runs_dir, resume, false).await
}

pub async fn run_task_with_options(
    state: Arc<ProxyState>,
    router_raw: Option<&Value>,
    cfg: RunConfig,
    approval: Approval,
    task: &str,
    runs_dir: &Path,
    resume: Option<&str>,
    ephemeral: bool,
) -> Result<RunReport> {
    if resume.is_some() && ephemeral {
        bail!("cannot combine `--resume` with `--ephemeral`");
    }
    let started = Instant::now();
    let router = Router::new(router_config(router_raw)?, state.route_tools());

    let (id, _log_path, mut log, effective_task, mut messages, mut used, mut rep, mut last_goal) =
        if let Some(resume_id) = resume {
            let clean_id = resume_id.trim_end_matches(".jsonl");
            let log_path = runs_dir.join(format!("{clean_id}.jsonl"));
            let rs = load_resumed_state(&log_path)?;
            let mut log = RunLog::open_existing(&log_path, rs.seq, rs.last_hash)?;
            log.ev("resume", json!({"id": clean_id, "prior_steps": rs.steps, "prior_messages": rs.messages.len()}));
            let rep = RunReport {
                id: clean_id.to_string(),
                outcome: Outcome::Error { detail: "not started".into() },
                steps: rs.steps,
                tool_calls: rs.tool_calls,
                writes_run: rs.writes_run,
                writes_declined: rs.writes_declined,
                writes_proposed: rs.writes_proposed,
                verifications: rs.verifications,
                resumed_from: Some(clean_id.to_string()),
                prompt_tokens: rs.prompt_tokens,
                completion_tokens: rs.completion_tokens,
                log: Some(log_path.clone()),
            };
            (clean_id.to_string(), Some(log_path), log, rs.task, rs.messages, rs.used, rep, rs.last_goal)
        } else {
            let id = format!("run-{}", soro_core::wal::now_ms());
            let (log_path, mut log) = if ephemeral {
                (None, RunLog::disabled())
            } else {
                let lp = runs_dir.join(format!("{id}.jsonl"));
                let lg = RunLog::open_new(&lp)?;
                (Some(lp), lg)
            };
            log.ev("start", json!({"id": id, "task": task, "model": cfg.model.model, "tools_in_catalog": router.len()}));
            let sys_msg = json!({"role": "system", "content": cfg.system_prompt.clone().unwrap_or_else(|| DEFAULT_SYSTEM.to_string())});
            let usr_msg = json!({"role": "user", "content": task});
            log.ev("msg", json!({"message": sys_msg}));
            log.ev("msg", json!({"message": usr_msg}));
            let rep = RunReport {
                id: id.clone(),
                outcome: Outcome::Error { detail: "not started".into() },
                steps: 0,
                tool_calls: 0,
                writes_run: vec![],
                writes_declined: vec![],
                writes_proposed: vec![],
                verifications: vec![],
                resumed_from: None,
                prompt_tokens: 0,
                completion_tokens: 0,
                log: log_path.clone(),
            };
            (id, log_path, log, task.to_string(), vec![sys_msg, usr_msg], BTreeSet::new(), rep, String::new())
        };

    let mut last_sig: Option<String> = None;
    let mut bad_calls_in_a_row = 0u32;
    llm::set_rate_pacing(cfg.mechanisms.rate_pacing);
    let mut empty_nudged = false;
    let mut deliverable_nudged = false;
    let mut repeats = 0u32;
    let mut nudged = false;
    // Tool errors seen so far (text -> count): different arguments that keep failing the same way
    // are no progress either (e.g. a server that refuses every write to a file).
    let mut error_counts: BTreeMap<String, u32> = BTreeMap::new();
    let mut same_error: Option<String> = None;
    // Successful file writes this run: (tool, path, content), for deliverable landing.
    let mut written: Vec<(String, String, String)> = Vec::new();
    let mut recent: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    // Citation grounding for document tasks (`[run.documents]`): deterministic, in Rust.
    let corpus = match &cfg.documents.corpus_dir {
        Some(d) => Some(cite::Corpus::load(d)?),
        None => None,
    };
    let cite_required = cfg.documents.always || soro_core::contract::extract(&effective_task).citations_required;
    let mut cite_rejections = 0u32;

    // On `--resume`, finish any dangling tool_calls from an interrupted final assistant turn before polling the LLM again.
    if resume.is_some() {
        let mut answered_ids: BTreeSet<String> = BTreeSet::new();
        for m in &messages {
            if m.get("role").and_then(Value::as_str) == Some("tool") {
                if let Some(tid) = m.get("tool_call_id").and_then(Value::as_str) {
                    answered_ids.insert(tid.to_string());
                }
            }
        }
        let pending_calls: Vec<(String, String, String)> = messages
            .last()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|tc| {
                let cid = tc.get("id").and_then(Value::as_str)?.to_string();
                if answered_ids.contains(&cid) {
                    return None;
                }
                let f = tc.get("function")?;
                let name = f.get("name").and_then(Value::as_str)?.to_string();
                let args = f.get("arguments").and_then(Value::as_str).unwrap_or("{}").to_string();
                Some((cid, name, args))
            })
            .collect();

        for (cid, name, raw_args) in pending_calls {
            rep.tool_calls += 1;
            let args: Value = match serde_json::from_str(&raw_args) {
                Ok(v @ Value::Object(_)) => v,
                Ok(Value::Null) | Err(_) if raw_args.trim().is_empty() => json!({}),
                _ => {
                    let tm = json!({"role": "tool", "tool_call_id": cid,
                        "content": format!("soro: arguments for `{}` are not a JSON object: {}", name, cut(&raw_args, 200))});
                    log.ev("msg", json!({"message": tm}));
                    messages.push(tm);
                    continue;
                }
            };
            let content = execute_single_call(
                &state,
                &router,
                &cfg,
                &approval,
                &name,
                args,
                &mut used,
                &mut rep,
                &mut log,
                &mut repeats,
                &mut false,
            )
            .await;
            let tm = json!({"role": "tool", "tool_call_id": cid, "content": content});
            log.ev("msg", json!({"message": tm}));
            messages.push(tm);
        }
    }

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

        let query = format!("{effective_task}\n{}", cut(&last_goal, 300));
        let (stage, cands) = router.candidates(&query, cfg.tools_per_step);
        let mut offered: Vec<String> = cands.iter().map(|c| c.name.clone()).collect();
        // Multi-step tasks ("read X, then store it in Y") span servers; one embedding of the whole
        // task lets the dominant clause crowd the others out. Add each clause's own top hits.
        let clauses = task_clauses(&effective_task);
        if cfg.mechanisms.clause_shortlist && clauses.len() > 1 {
            for clause in &clauses {
                for c in router.candidates(clause, 3).1 {
                    if !offered.contains(&c.name) {
                        offered.push(c.name);
                    }
                }
            }
        }
        for u in &used {
            if !offered.contains(u) {
                offered.push(u.clone());
            }
        }
        let mut tool_defs: Vec<Value> = offered
            .iter()
            .filter_map(|n| router.tool(n))
            .map(|t| {
                let schema = if t.card.input_schema.is_object() { t.card.input_schema.clone() } else { json!({"type": "object"}) };
                json!({"type": "function", "function": {"name": t.name, "description": cut(&t.card.description, 1000), "parameters": schema}})
            })
            .collect();
        // Escape hatch: the shortlist can miss the tool a step needs; let the model search the catalog.
        if cfg.mechanisms.find_tools { tool_defs.push(json!({"type": "function", "function": {
            "name": FIND_TOOLS,
            "description": "Search the full tool catalog when none of the offered tools fits what you need to do. \
                            Returns matching tool names and descriptions; they are offered to you from the next step on.",
            "parameters": {"type": "object", "properties": {"query": {"type": "string",
                "description": "What you need to do, in plain words"}}, "required": ["query"]}}})); }

        let compacted = maybe_compact_messages(&mut messages, &cfg.compact, &mut log, &mut rep).await;
        if compacted {
            log.ev("compact_applied", json!({"messages_now": messages.len()}));
        }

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
        let max_retries = cfg.max_retries;
        let backoff_ms = cfg.retry_backoff_ms;
        let reply = match tokio::task::spawn_blocking(move || {
            llm::chat_with_retry(&mcfg, &ctx, &tool_defs, max_retries, backoff_ms)
        })
        .await?
        {
            Ok(r) => {
                bad_calls_in_a_row = 0;
                r
            }
            Err(e) => match e.downcast_ref::<llm::BadToolCall>() {
                // The provider rejected the model's malformed tool call: say what was wrong and let it
                // retry (bounded by max_steps and by 5 in a row), instead of ending the run.
                Some(bad) if cfg.mechanisms.bad_call_recovery && bad_calls_in_a_row < 5 => {
                    bad_calls_in_a_row += 1;
                    log.ev("bad_tool_call", json!({"step": rep.steps, "message": bad.message}));
                    // Name the expected parameters of the tool the provider complained about.
                    let hint = bad
                        .message
                        .split("for tool ")
                        .nth(1)
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|name| router.tool(name))
                        .map(|t| {
                            let s = &t.card.input_schema;
                            let req: Vec<&str> = s["required"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                            let props: Vec<String> = s["properties"]
                                .as_object()
                                .into_iter()
                                .flatten()
                                .map(|(k, v)| {
                                    let ty = v["type"].as_str().unwrap_or("any");
                                    if req.contains(&k.as_str()) { format!("{k}: {ty} (required)") } else { format!("{k}: {ty}") }
                                })
                                .collect();
                            format!(" `{}` takes {{{}}}.", t.name, props.join(", "))
                        })
                        .unwrap_or_default();
                    let fix = json!({"role": "user", "content": format!(
                        "Your last tool call was rejected as invalid: {}.{hint} Call the tool again with arguments \
                         that are valid JSON and match its parameter schema exactly.",
                        bad.message)});
                    log.ev("msg", json!({"message": fix}));
                    messages.push(fix);
                    continue 'run;
                }
                _ => break Outcome::Error { detail: format!("model call failed: {e:#}") },
            },
        };
        rep.prompt_tokens += reply.prompt_tokens;
        rep.completion_tokens += reply.completion_tokens;
        log.ev("usage", json!({"prompt_tokens": reply.prompt_tokens, "completion_tokens": reply.completion_tokens, "retries": reply.retries}));
        if !reply.reasoning.is_empty() {
            log.ev("reasoning", json!({"step": rep.steps, "text": reply.reasoning}));
        }
        log.ev(
            "assistant",
            json!({
                "step": rep.steps,
                "content": reply.content,
                "tool_calls": reply.tool_calls.iter().map(|c| json!({"name": c.name, "arguments": c.arguments})).collect::<Vec<_>>()
            }),
        );

        let mut am = json!({"role": "assistant", "content": reply.content});
        if !reply.tool_calls.is_empty() {
            am["tool_calls"] = reply
                .tool_calls
                .iter()
                .map(|c| json!({"id": c.id, "type": "function", "function": {"name": c.name, "arguments": c.arguments}}))
                .collect();
        }
        log.ev("msg", json!({"message": am}));
        messages.push(am);
        if !reply.content.is_empty() {
            last_goal = reply.content.clone();
        }

        if reply.tool_calls.is_empty() {
            // An empty turn (no text, no tool call) is not an answer: some models stop after
            // reasoning without emitting anything. Ask once to continue before accepting it.
            if cfg.mechanisms.empty_nudge && reply.content.trim().is_empty() && !empty_nudged {
                empty_nudged = true;
                log.ev("empty_reply", json!({"step": rep.steps}));
                let m = json!({"role": "user", "content":
                    "Your last reply was empty. Continue the task: call the next tool you need, or give your final answer."});
                log.ev("msg", json!({"message": m}));
                messages.push(m);
                continue 'run;
            }
            if cfg.mechanisms.deliverable_check && !deliverable_nudged && !approval.plan_only && !rep.writes_run.is_empty() {
                let missing: Vec<String> =
                    task_deliverables(&effective_task).into_iter().filter(|p| !std::path::Path::new(p).exists()).collect();
                if !missing.is_empty() {
                    deliverable_nudged = true;
                    log.ev("deliverable_missing", json!({"step": rep.steps, "missing": missing}));
                    let m = json!({"role": "user", "content": format!(
                        "Before finishing: the task asks for {} but it does not exist yet. Create it, or explain why you cannot.",
                        missing.join(", "))});
                    log.ev("msg", json!({"message": m}));
                    messages.push(m);
                    continue 'run;
                }
            }
            if let (Some(c), true) = (&corpus, cite_required && cite_rejections < cfg.documents.max_rejections) {
                let mut text = reply.content.clone();
                for p in task_deliverables(&effective_task) {
                    // .docx deliverables written by bench/lab keep a text sidecar under output/.soro/.
                    let path = std::path::Path::new(&p);
                    let side = path.parent().map(|d| d.join(".soro").join(format!("{}.txt", path.file_name().unwrap_or_default().to_string_lossy())));
                    if let Some(t) = side.and_then(|s| std::fs::read_to_string(s).ok()).or_else(|| std::fs::read_to_string(path).ok()) {
                        text.push('\n');
                        text.push_str(&t);
                    }
                }
                let (checked, fails) = c.verify(&text, cfg.documents.min_quote_words);
                log.ev("citations", json!({"checked": checked, "failed": fails.len()}));
                if !fails.is_empty() {
                    cite_rejections += 1;
                    let lines: Vec<String> = fails.iter().map(|f| match (f.kind, &f.nearest) {
                        ("document_not_found", _) => format!("- cited document {:?} is not among the source documents", f.quote),
                        (_, Some((doc, near))) => format!("- not found verbatim: {:?}\n  closest source text ({doc}): {:?}", cut(&f.quote, 160), cut(near, 240)),
                        _ => format!("- not found verbatim: {:?}", cut(&f.quote, 160)),
                    }).collect();
                    let m = json!({"role": "user", "content": format!(
                        "soro citation check: some quotations do not appear verbatim in the source documents. Quote the documents \
                         exactly (or paraphrase without quotation marks), then save the deliverable again and finish.\n{}", lines.join("\n"))});
                    log.ev("msg", json!({"message": m}));
                    messages.push(m);
                    continue 'run;
                }
            }
            if cfg.mechanisms.deliverable_landing && !approval.plan_only {
                for target in task_deliverables(&effective_task) {
                    if std::path::Path::new(&target).exists() {
                        continue;
                    }
                    let Some(content) = landing_content(&target, &written, &reply.content).map(str::to_string) else { continue };
                    // Same write tool the run already used, else any tool named like a file writer.
                    let tool = written.last().map(|w| w.0.clone()).or_else(|| {
                        state.route_tools().into_iter().map(|t| t.name).find(|n| n.ends_with("write_file"))
                    });
                    let Some(tool) = tool else { continue };
                    log.ev("deliverable_landing", json!({"target": target, "tool": tool, "bytes": content.len()}));
                    rep.tool_calls += 1;
                    let out = execute_single_call(&state, &router, &cfg, &approval, &tool,
                        json!({"path": target, "content": content}), &mut used, &mut rep, &mut log, &mut repeats, &mut false).await;
                    log.ev("deliverable_landed", json!({"target": target, "result": cut(&out, 200)}));
                }
            }
            break Outcome::Done { answer: reply.content };
        }

        for call in &reply.tool_calls {
            rep.tool_calls += 1;
            let parsed = serde_json::from_str::<Value>(&call.arguments);
            let parsed = match parsed {
                Err(_) if cfg.mechanisms.json_repair => match repair_json(&call.arguments) {
                    Some(v) => {
                        log.ev("json_repaired", json!({"tool": call.name}));
                        Ok(v)
                    }
                    None => parsed,
                },
                other => other,
            };
            let args: Value = match parsed {
                Ok(v @ Value::Object(_)) => v,
                Ok(Value::Null) | Err(_) if call.arguments.trim().is_empty() => json!({}),
                _ => {
                    let tm = json!({"role": "tool", "tool_call_id": call.id,
                        "content": format!("soro: arguments for `{}` are not a JSON object: {}", call.name, cut(&call.arguments, 200))});
                    log.ev("msg", json!({"message": tm}));
                    messages.push(tm);
                    continue;
                }
            };
            if call.name == FIND_TOOLS {
                let q = args.get("query").and_then(Value::as_str).unwrap_or_default();
                let found = router.candidates(q, 8).1;
                let mut lines = Vec::new();
                for c in &found {
                    used.insert(c.name.clone()); // offered from the next step on
                    lines.push(format!("- {}: {}", c.name, cut(&c.description, 160)));
                }
                log.ev("find_tools", json!({"query": q, "found": found.iter().map(|c| &c.name).collect::<Vec<_>>()}));
                let tm = json!({"role": "tool", "tool_call_id": call.id, "content": if lines.is_empty() {
                    "No matching tools.".to_string()
                } else {
                    format!("Matching tools (available from your next step):\n{}", lines.join("\n"))
                }});
                log.ev("msg", json!({"message": tm}));
                messages.push(tm);
                continue;
            }
            let sig = format!("{}|{}", call.name, soro_core::tool::canonical(&args));
            let cycling = cfg.mechanisms.loop_break && in_cycle(&recent, &sig);
            recent.push_back(sig.clone());
            if recent.len() > 6 {
                recent.pop_front();
            }
            if last_sig.as_deref() == Some(&sig) {
                repeats += 1;
            } else {
                repeats = 0;
                last_sig = Some(sig);
            }
            if cycling {
                log.ev("loop_detected", json!({"tool": call.name}));
                repeats = repeats.max(2);
            }
            let write_args = (args.get("path").and_then(Value::as_str).map(str::to_string),
                              args.get("content").and_then(Value::as_str).map(str::to_string));

            let mut upstream_error = false;
            let writes_before = rep.writes_run.len();
            let content = execute_single_call(
                &state,
                &router,
                &cfg,
                &approval,
                &call.name,
                args,
                &mut used,
                &mut rep,
                &mut log,
                &mut repeats,
                &mut upstream_error,
            )
            .await;
            if let (Some(path), Some(body), false) = (&write_args.0, &write_args.1, upstream_error) {
                if rep.writes_run.len() > writes_before {
                    written.push((call.name.clone(), path.clone(), body.clone()));
                }
            }
            if cfg.mechanisms.same_error_stop && upstream_error {
                let key = format!("{}: {}", call.name, cut(&content, 300));
                let n = error_counts.entry(key.clone()).or_insert(0);
                *n += 1;
                if *n >= 2 {
                    repeats = repeats.max(2);
                    same_error = Some(key);
                }
            }
            let content = if cfg.mechanisms.env_error_hint && upstream_error && is_env_error(&content) {
                log.ev("env_error", json!({"tool": call.name}));
                format!("{content}\nsoro: this error comes from the environment or the server, not from your arguments. \
                         Retrying with different arguments will not help; continue without it or report it.")
            } else {
                content
            };
            let tm = json!({"role": "tool", "tool_call_id": call.id, "content": content});
            log.ev("msg", json!({"message": tm}));
            messages.push(tm);
        }

        if repeats >= 2 {
            if nudged {
                break 'run Outcome::Stuck {
                    detail: match &same_error {
                        Some(e) => format!("the same tool error kept recurring after a warning: {e}"),
                        None => format!("repeated the same call after a warning: {}", last_sig.clone().unwrap_or_default()),
                    },
                };
            }
            nudged = true;
            log.ev("stuck_warning", json!({"signature": last_sig, "same_error": same_error}));
            let nudge_msg = if let Some(e) = &same_error {
                json!({"role": "user", "content": format!(
                    "soro: this keeps failing with the same error ({e}). Changing the arguments will not fix it. \
                     Do not try again. Give your final answer and say what is blocking you.")})
            } else { json!({"role": "user", "content":
                "soro: you are repeating the same tool call and it is not making progress. Stop calling it. \
                 Summarise what you found so far and give your final answer, or say what is blocking you."}) };
            log.ev("msg", json!({"message": nudge_msg}));
            messages.push(nudge_msg);
        }
    };

    rep.outcome = outcome;
    log.ev(
        "end",
        json!({
            "outcome": rep.outcome,
            "steps": rep.steps,
            "tool_calls": rep.tool_calls,
            "writes_run": rep.writes_run,
            "writes_declined": rep.writes_declined,
            "writes_proposed": rep.writes_proposed,
            "verifications": rep.verifications,
            "resumed_from": rep.resumed_from,
            "prompt_tokens": rep.prompt_tokens,
            "completion_tokens": rep.completion_tokens,
            "wall_ms": started.elapsed().as_millis() as u64
        }),
    );
    let _ = id;
    Ok(rep)
}

fn extractive_summary(slice: &[Value]) -> String {
    let mut bullets = Vec::new();
    for m in slice {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("unknown");
        let content = m.get("content").and_then(Value::as_str).unwrap_or_default().trim();
        if role == "assistant" {
            if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                let names: Vec<&str> = tcs
                    .iter()
                    .filter_map(|tc| tc.pointer("/function/name").and_then(Value::as_str))
                    .collect();
                if !names.is_empty() {
                    bullets.push(format!("- assistant called: {}", names.join(", ")));
                }
            }
            if !content.is_empty() {
                bullets.push(format!("- assistant: {}", cut(content, 160)));
            }
        } else if role == "tool" {
            if !content.is_empty() {
                bullets.push(format!("- tool result: {}", cut(content, 180)));
            }
        } else if !content.is_empty() {
            bullets.push(format!("- {role}: {}", cut(content, 160)));
        }
    }
    if bullets.len() > 24 {
        let tail = bullets.split_off(bullets.len() - 24);
        format!("(omitted {} earlier items)\n{}", bullets.len(), tail.join("\n"))
    } else {
        bullets.join("\n")
    }
}

async fn maybe_compact_messages(
    messages: &mut Vec<Value>,
    compact: &CompactConfig,
    log: &mut RunLog,
    rep: &mut RunReport,
) -> bool {
    if compact.trigger_chars == 0 || messages.len() <= 2 + compact.keep_recent {
        return false;
    }
    let before_chars: usize = messages.iter().map(|m| m.to_string().len()).sum();
    if before_chars < compact.trigger_chars {
        return false;
    }

    let mut split_at = messages.len().saturating_sub(compact.keep_recent).max(2);
    // Never split an assistant(tool_calls) turn from its matching tool responses.
    while split_at < messages.len() && messages[split_at].get("role").and_then(Value::as_str) == Some("tool") {
        split_at += 1;
    }
    if split_at <= 2 || split_at >= messages.len() {
        return false;
    }

    let middle = messages[2..split_at].to_vec();
    let fallback = extractive_summary(&middle);
    let mut used_model = false;
    let summary_text = if let Some(mcfg) = compact.model.clone() {
        let prompt_msgs = vec![
            json!({
                "role": "system",
                "content": "Summarize these prior agent tool steps into concise factual bullets: files read/written, entities/IDs discovered, errors encountered, and open items."
            }),
            json!({"role": "user", "content": fallback}),
        ];
        match tokio::task::spawn_blocking(move || llm::chat_with_retry(&mcfg, &prompt_msgs, &[], 1, 250)).await {
            Ok(Ok(reply)) if !reply.content.trim().is_empty() => {
                rep.prompt_tokens += reply.prompt_tokens;
                rep.completion_tokens += reply.completion_tokens;
                used_model = true;
                reply.content
            }
            _ => fallback,
        }
    } else {
        fallback
    };

    let dropped = split_at - 2;
    let summary_msg = json!({
        "role": "user",
        "content": format!("[soro compacted summary of {dropped} earlier messages]:\n{summary_text}")
    });
    messages.splice(2..split_at, std::iter::once(summary_msg));
    let after_chars: usize = messages.iter().map(|m| m.to_string().len()).sum();
    log.ev(
        "compact",
        json!({
            "dropped_messages": dropped,
            "before_chars": before_chars,
            "after_chars": after_chars,
            "used_model": used_model
        }),
    );
    true
}

/// Terminal confirmation for a write. Reads one line from stdin.
fn ask_user(tool: &str, args: &Value) -> bool {
    eprint!("\nsoro: the agent wants to run `{tool}` with {}\n      allow? [y/N] ", cut(&args.to_string(), 500));
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn compaction_preserves_head_and_tool_turn_boundaries() {
        let mut msgs = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "do task"}),
        ];
        for i in 0..8 {
            msgs.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{"id": format!("c{i}"), "type": "function", "function": {"name": "fs__read_file", "arguments": "{}"}}]
            }));
            msgs.push(json!({"role": "tool", "tool_call_id": format!("c{i}"), "content": "x".repeat(500)}));
        }
        let cfg = CompactConfig { trigger_chars: 1000, keep_recent: 3, model: None };
        let mut log = RunLog::disabled();
        let mut rep = RunReport {
            id: "r1".into(),
            outcome: Outcome::Error { detail: "pending".into() },
            steps: 0,
            tool_calls: 0,
            writes_run: vec![],
            writes_declined: vec![],
            writes_proposed: vec![],
            verifications: vec![],
            resumed_from: None,
            prompt_tokens: 0,
            completion_tokens: 0,
            log: None,
        };
        assert!(maybe_compact_messages(&mut msgs, &cfg, &mut log, &mut rep).await);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert!(msgs[2]["content"].as_str().unwrap().contains("[soro compacted summary"));
        // Verify the message right after the summary is never an orphaned `tool` message.
        assert_ne!(msgs[3]["role"], "tool");
    }

    #[test]
    fn run_log_hash_chain_detects_tampering() {
        let dir = std::env::temp_dir().join(format!("soro-runlog-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("run-1.jsonl");
        {
            let mut log = RunLog::open_new(&p).unwrap();
            log.ev("start", json!({"id": "run-1", "task": "demo"}));
            log.ev("step", json!({"step": 1}));
        }
        assert_eq!(verify_run_log(&p).unwrap(), 2);

        let lines: Vec<String> = std::fs::read_to_string(&p).unwrap().lines().map(str::to_string).collect();
        let tampered = lines[0].replace("demo", "evil");
        std::fs::write(&p, format!("{tampered}\n{}\n", lines[1])).unwrap();
        assert!(verify_run_log(&p).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
