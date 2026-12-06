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
    for attempt in 0..=max_retries {
        let mut req = ureq::post(&url).timeout(Duration::from_secs(cfg.timeout_s.max(1)));
        if let Some(k) = &key {
            req = req.set("Authorization", &format!("Bearer {k}"));
        }
        match req.send_json(body.clone()) {
            Ok(ok_resp) => {
                let resp: Value = ok_resp.into_json()?;
                return parse_reply(&resp);
            }
            Err(ureq::Error::Status(code, resp)) => {
                let retryable = code == 429 || (500..=599).contains(&code);
                let retry_after_ms = resp
                    .header("Retry-After")
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|s| s.saturating_mul(1000).min(10_000));
                let detail = resp.into_string().unwrap_or_default();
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
    })
}
