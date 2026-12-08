//! OpenAI-compatible chat completions with tool calling (Ollama, vLLM, llama.cpp server, LM Studio,
//! OpenAI, OpenRouter, ...). Blocking HTTP with transient 429/5xx retry; call from `spawn_blocking`.

use std::time::Duration;

use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use soro_route::engine::{strip_thinking, LlmConfig};

#[derive(Debug, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw arguments string as the model produced it.
    pub arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct Reply {
    /// Visible answer text with thinking removed.
    pub content: String,
    /// Reasoning: `reasoning_content` / `reasoning` field, plus any inline <think> blocks. Logged, never acted on.
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// HTTP retries (429 / 5xx / transport) before this reply; rate limiting shows up here.
    pub retries: u32,
}

/// The server rejected the model's own tool call (malformed or schema-invalid arguments), e.g.
/// Groq `tool_use_failed`, vLLM/Ollama "failed to parse tool call". Not fatal for an agent loop:
/// the model can be told what was wrong and try again.
#[derive(Debug, Clone)]
pub struct BadToolCall {
    pub message: String,
    /// The raw call the provider rejected (Groq `failed_generation`), when it returns one: lets the
    /// harness repair and run it instead of asking the model again.
    pub failed_generation: Option<String>,
    /// The provider's error body (truncated), for diagnosis in the run log.
    pub raw: String,
}

impl std::fmt::Display for BadToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "model produced an invalid tool call: {}", self.message)
    }
}

impl std::error::Error for BadToolCall {}

/// Recognise a provider's "your model's tool call was invalid" 400 response.
pub fn bad_tool_call(code: u16, body: &str) -> Option<BadToolCall> {
    if code != 400 {
        return None;
    }
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let err = v.get("error").unwrap_or(&v);
    let msg = err.get("message").and_then(Value::as_str).unwrap_or(body);
    let code_s = err.get("code").and_then(Value::as_str).unwrap_or_default();
    let lower = msg.to_ascii_lowercase();
    let hit = code_s == "tool_use_failed"
        || lower.contains("tool call validation failed")
        || lower.contains("failed to parse tool call")
        || lower.contains("invalid tool call");
    let failed_generation = err.get("failed_generation").and_then(Value::as_str).map(str::to_string);
    hit.then(|| BadToolCall { message: msg.chars().take(500).collect(), failed_generation, raw: body.chars().take(2000).collect() })
}

/// Recover (tool name, arguments) from a rejected raw generation. Handles a JSON object with
/// name/arguments, OpenAI-style function wrappers, harmony-style `to=functions.NAME ... {args}`,
/// and bare argument objects (then `default_tool` is used). Arguments are repaired with `repair`.
pub fn salvage_call(raw: &str, default_tool: &str, repair: impl Fn(&str) -> Option<Value>) -> Option<(String, Value)> {
    let name_hint = raw.split("functions.").nth(1).map(|r| r.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect::<String>())
        .filter(|n| !n.is_empty());
    let v = repair(raw)?;
    // {"name": "...", "arguments": {...} | "..."} or {"function": {...}}
    let obj = v.get("function").cloned().unwrap_or(v.clone());
    if let Some(name) = obj.get("name").and_then(Value::as_str) {
        let args = match obj.get("arguments").or_else(|| obj.get("parameters")) {
            Some(Value::String(s)) => repair(s)?,
            Some(a @ Value::Object(_)) => a.clone(),
            _ => serde_json::json!({}),
        };
        return Some((name.to_string(), args));
    }
    Some((name_hint.unwrap_or_else(|| default_tool.to_string()), v))
}

/// Proactive rate pacing (`[run.mechanisms] rate_pacing`): remember the provider's remaining-token
/// budget and reset time from `x-ratelimit-*` headers, and wait before a request that would exceed it.
static PACING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static BUDGET: std::sync::Mutex<Option<(u64, std::time::Instant)>> = std::sync::Mutex::new(None);

pub fn set_rate_pacing(on: bool) {
    PACING.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Parse durations like "134ms", "7.5s", "1m26.4s".
pub fn parse_reset(s: &str) -> Option<Duration> {
    let s = s.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.parse::<f64>().ok().map(|v| Duration::from_secs_f64(v / 1000.0));
    }
    let mut total = 0.0;
    let mut num = String::new();
    for c in s.chars() {
        match c {
            '0'..='9' | '.' => num.push(c),
            'h' | 'm' | 's' => {
                let v: f64 = num.parse().ok()?;
                total += v * match c { 'h' => 3600.0, 'm' => 60.0, _ => 1.0 };
                num.clear();
            }
            _ => return None,
        }
    }
    if !num.is_empty() {
        total += num.parse::<f64>().ok()?;
    }
    Some(Duration::from_secs_f64(total))
}

fn pace_before(est_tokens: u64) {
    if !PACING.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let wait = BUDGET.lock().ok().and_then(|b| {
        let (remaining, reset_at) = (*b)?;
        let now = std::time::Instant::now();
        (est_tokens > remaining && reset_at > now).then(|| (reset_at - now).min(Duration::from_secs(60)))
    });
    if let Some(w) = wait {
        std::thread::sleep(w);
    }
}

fn record_budget(resp: &ureq::Response) {
    let remaining = resp.header("x-ratelimit-remaining-tokens").and_then(|v| v.trim().parse::<u64>().ok());
    let reset = resp.header("x-ratelimit-reset-tokens").and_then(parse_reset);
    if let (Some(r), Some(d), Ok(mut b)) = (remaining, reset, BUDGET.lock()) {
        *b = Some((r, std::time::Instant::now() + d));
    }
}

pub fn chat(cfg: &LlmConfig, messages: &[Value], tools: &[Value]) -> Result<Reply> {
    chat_with_retry(cfg, messages, tools, 3, 500)
}

pub fn chat_with_retry(
    cfg: &LlmConfig,
    messages: &[Value],
    tools: &[Value],
    max_retries: u32,
    backoff_ms: u64,
) -> Result<Reply> {
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let key = match &cfg.api_key_env {
        Some(var) => Some(std::env::var(var).map_err(|_| anyhow!("environment variable {var} is not set"))?),
        None => None,
    };
    let mut body = json!({"model": cfg.model, "messages": messages, "temperature": 0});
    if !tools.is_empty() {
        body["tools"] = Value::Array(tools.to_vec());
        body["tool_choice"] = "auto".into();
    }

    let mut last_err: Option<anyhow::Error> = None;
    let est_tokens = (body.to_string().len() / 4) as u64 + 512;
    for attempt in 0..=max_retries {
        pace_before(est_tokens);
        let mut req = ureq::post(&url).timeout(Duration::from_secs(cfg.timeout_s.max(1)));
        if let Some(k) = &key {
            req = req.set("Authorization", &format!("Bearer {k}"));
        }
        match req.send_json(body.clone()) {
            Ok(ok_resp) => {
                record_budget(&ok_resp);
                let resp: Value = ok_resp.into_json()?;
                let mut reply = parse_reply(&resp)?;
                reply.retries = attempt;
                return Ok(reply);
            }
            Err(ureq::Error::Status(code, resp)) => {
                let retryable = code == 429 || (500..=599).contains(&code);
                // Providers send whole or fractional seconds ("7", "7.5"). Per-minute token limits
                // (e.g. Groq free tier) need waits of up to a minute, so honour up to 60 s.
                let retry_after_ms = resp
                    .header("Retry-After")
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|s| s.is_finite() && *s >= 0.0)
                    .map(|s| ((s * 1000.0) as u64).min(60_000));
                let detail = resp.into_string().unwrap_or_default();
                if let Some(bad) = bad_tool_call(code, &detail) {
                    return Err(anyhow::Error::new(bad));
                }
                let err = anyhow!("LLM request to {url} returned HTTP {code}: {detail}");
                if !retryable || attempt >= max_retries {
                    return Err(err);
                }
                last_err = Some(err);
                let wait = retry_after_ms.unwrap_or_else(|| {
                    backoff_ms.saturating_mul(1u64.checked_shl(attempt).unwrap_or(16)).min(15_000)
                });
                std::thread::sleep(Duration::from_millis(wait.max(1)));
            }
            Err(ureq::Error::Transport(t)) => {
                let err = anyhow!("LLM transport error to {url}: {t}");
                if attempt >= max_retries {
                    return Err(err);
                }
                last_err = Some(err);
                let wait = backoff_ms.saturating_mul(1u64.checked_shl(attempt).unwrap_or(16)).min(15_000);
                std::thread::sleep(Duration::from_millis(wait.max(1)));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("LLM request to {url} failed")))
}

fn parse_reply(resp: &Value) -> Result<Reply> {
    let msg = resp.pointer("/choices/0/message").ok_or_else(|| anyhow!("no choices[0].message in LLM reply"))?;
    let raw = msg.get("content").and_then(Value::as_str).unwrap_or_default();
    let content = strip_thinking(raw).trim().to_string();
    let mut reasoning = String::new();
    for k in ["reasoning_content", "reasoning"] {
        if let Some(r) = msg.get(k).and_then(Value::as_str) {
            reasoning.push_str(r);
        }
    }
    if let (Some(a), Some(b)) = (raw.find("<think>"), raw.find("</think>")) {
        if b > a {
            reasoning.push_str(&raw[a + 7..b]);
        }
    }
    let tool_calls = msg
        .get("tool_calls")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, c)| {
            let f = c.get("function")?;
            Some(ToolCall {
                id: c.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("call_{i}")),
                name: f.get("name")?.as_str()?.to_string(),
                arguments: match f.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(), // some servers send an object
                    None => "{}".into(),
                },
            })
        })
        .collect();
    Ok(Reply {
        content,
        reasoning,
        tool_calls,
        prompt_tokens: resp.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
        completion_tokens: resp.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0),
        retries: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_provider_bad_tool_call_errors() {
        let groq = r#"{"error":{"message":"tool call validation failed: parameters for tool x did not match schema: errors: [missing properties: 'a']","type":"invalid_request_error","code":"tool_use_failed","failed_generation":"<tool_call>"}}"#;
        assert!(bad_tool_call(400, groq).unwrap().message.contains("missing properties"));
        assert!(bad_tool_call(400, r#"{"error":{"message":"Failed to parse tool call arguments"}}"#).is_some());
        assert!(bad_tool_call(400, r#"{"error":{"message":"model not found"}}"#).is_none());
        assert!(bad_tool_call(500, groq).is_none());
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn parses_rate_limit_reset_formats() {
        assert_eq!(parse_reset("134ms"), Some(Duration::from_millis(134)));
        assert_eq!(parse_reset("7.5s"), Some(Duration::from_millis(7500)));
        assert_eq!(parse_reset("1m26.4s"), Some(Duration::from_millis(86_400)));
        assert_eq!(parse_reset("bogus"), None);
    }
}
