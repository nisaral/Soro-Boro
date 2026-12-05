//! Pluggable rerank engines. Every engine sees the same shortlist and returns a [`Pick`];
//! the [`crate::gate`] then decides execute / ask / abstain.
//!
//! - `embed`     : MiniLM cosine only (no reranker; confidence is a softmax over cosines).
//! - `llm`       : any OpenAI-compatible `/chat/completions` endpoint: Ollama, vLLM, llama.cpp server,
//!                 LM Studio, OpenAI, OpenRouter, ... (feature `remote`).
//! - `soro-http` : Soro-Kev pointer model served by `soro-boro serve` (`POST /route`) (feature `remote`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::gate::Pick;

/// A shortlisted tool as engines see it.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Shortlist score (cosine or BM25), best first.
    pub score: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(tag = "engine", rename_all = "kebab-case")]
pub enum EngineConfig {
    #[default]
    Embed,
    Llm(LlmConfig),
    SoroHttp(SoroHttpConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    /// e.g. http://localhost:11434/v1 (Ollama), http://localhost:8000/v1 (vLLM), https://api.openai.com/v1
    pub base_url: String,
    pub model: String,
    /// Name of the environment variable holding the API key (never the key itself). Optional for local servers.
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default = "d_timeout")]
    pub timeout_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoroHttpConfig {
    /// e.g. http://127.0.0.1:8765 (`soro-boro serve`)
    pub url: String,
    #[serde(default = "d_timeout")]
    pub timeout_s: u64,
}

fn d_timeout() -> u64 {
    30
}

impl EngineConfig {
    pub fn name(&self) -> String {
        match self {
            EngineConfig::Embed => "embed".into(),
            EngineConfig::Llm(c) => format!("llm:{}", c.model),
            EngineConfig::SoroHttp(_) => "soro-http".into(),
        }
    }

    pub fn pick(&self, request: &str, cands: &[Candidate]) -> anyhow::Result<Pick> {
        match self {
            EngineConfig::Embed => Ok(embed_pick(cands)),
            #[cfg(feature = "remote")]
            EngineConfig::Llm(c) => remote::llm_pick(c, request, cands),
            #[cfg(feature = "remote")]
            EngineConfig::SoroHttp(c) => remote::soro_http_pick(c, request, cands),
            #[cfg(not(feature = "remote"))]
            _ => {
                let _ = request;
                anyhow::bail!("engine {} needs soro built with the `remote` feature", self.name())
            }
        }
    }
}

/// Softmax over cosines with a sharp temperature: a ranking signal, not a calibrated probability.
fn embed_pick(cands: &[Candidate]) -> Pick {
    let t = 0.05f32;
    let m = cands.iter().map(|c| c.score).fold(f32::MIN, f32::max);
    let ex: Vec<f32> = cands.iter().map(|c| ((c.score - m) / t).exp()).collect();
    let z: f32 = ex.iter().sum();
    Pick {
        tool: cands.first().map(|c| c.name.clone()),
        confidence: ex.first().map(|e| e / z).unwrap_or(0.0),
        ranked: cands.iter().map(|c| (c.name.clone(), c.score)).collect(),
        engine: "embed".into(),
        note: None,
    }
}

/// The prompt for LLM engines. Public so tests and docs show exactly what is sent.
pub fn llm_messages(request: &str, cands: &[Candidate]) -> Value {
    let mut list = String::new();
    for (i, c) in cands.iter().enumerate() {
        let d: String = c.description.chars().take(400).collect();
        list.push_str(&format!("[{i}] {}: {}\n", c.name, d.replace('\n', " ")));
    }
    serde_json::json!([
        {"role": "system", "content":
            "You route a user request to exactly one tool from a numbered list, or to none if no tool fits. \
             Pick none rather than a merely related tool. Reply with JSON only: \
             {\"tool\": <number or null>, \"confidence\": <number between 0 and 1>}"},
        {"role": "user", "content": format!("Request: {request}\n\nTools:\n{list}")}
    ])
}

/// Remove reasoning-model thinking: `<think>…</think>` / `<thinking>…</thinking>` blocks, and an
/// unclosed leading block (output cut off mid-thought) is dropped entirely.
pub fn strip_thinking(text: &str) -> String {
    let mut s = text.to_string();
    for (open, close) in [("<think>", "</think>"), ("<thinking>", "</thinking>"), ("<reasoning>", "</reasoning>")] {
        while let Some(a) = s.find(open) {
            match s[a..].find(close) {
                Some(b) => s.replace_range(a..a + b + close.len(), ""),
                None => s.truncate(a),
            }
        }
    }
    s
}

/// Every balanced `{...}` object in the text (string-aware), in order.
fn json_objects(text: &str) -> Vec<Value> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            let (mut depth, mut in_str, mut esc, mut j) = (0i32, false, false, i);
            while j < b.len() {
                let c = b[j];
                if in_str {
                    if esc { esc = false } else if c == b'\\' { esc = true } else if c == b'"' { in_str = false }
                } else if c == b'"' { in_str = true } else if c == b'{' { depth += 1 } else if c == b'}' {
                    depth -= 1;
                    if depth == 0 { break; }
                }
                j += 1;
            }
            if j < b.len() {
                if let Ok(v) = serde_json::from_str::<Value>(&text[i..=j]) {
                    out.push(v);
                    i = j + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

/// Parse `{"tool": n|null, "confidence": x}` from model output. Thinking blocks are removed first;
/// prose and code fences are tolerated; the last object that has a `tool` key wins (models often
/// restate an example first).
pub fn parse_llm_choice(text: &str, n: usize) -> anyhow::Result<(Option<usize>, f32)> {
    let clean = strip_thinking(text);
    let v = json_objects(&clean)
        .into_iter()
        .rev()
        .find(|v| v.get("tool").is_some())
        .ok_or_else(|| anyhow::anyhow!("no {{\"tool\": ...}} object in model reply: {:.200}", clean.trim()))?;
    let conf = v.get("confidence").and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 1.0) as f32;
    let tool = match v.get("tool") {
        None | Some(Value::Null) => None,
        Some(Value::Number(x)) => x.as_u64().map(|i| i as usize),
        Some(Value::String(s)) => s.trim().parse::<usize>().ok(),
        _ => None,
    };
    match tool {
        Some(i) if i >= n => anyhow::bail!("model picked tool {i}, but only {n} were listed"),
        t => Ok((t, conf)),
    }
}

#[cfg(feature = "remote")]
mod remote {
    use std::time::Duration;

    use super::*;

    pub fn llm_pick(c: &LlmConfig, request: &str, cands: &[Candidate]) -> anyhow::Result<Pick> {
        let url = format!("{}/chat/completions", c.base_url.trim_end_matches('/'));
        let mut req = ureq::post(&url).timeout(Duration::from_secs(c.timeout_s));
        if let Some(var) = &c.api_key_env {
            let key = std::env::var(var).map_err(|_| anyhow::anyhow!("environment variable {var} is not set"))?;
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let body = serde_json::json!({"model": c.model, "messages": llm_messages(request, cands), "temperature": 0});
        let resp: Value = req.send_json(body).map_err(|e| anyhow::anyhow!("LLM request to {url} failed: {e}"))?.into_json()?;
        let text = resp.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or_default();
        let (idx, conf) = parse_llm_choice(text, cands.len())?;
        let mut ranked: Vec<(String, f32)> = cands.iter().map(|c| (c.name.clone(), c.score)).collect();
        if let Some(i) = idx {
            let chosen = ranked.remove(i);
            ranked.insert(0, chosen);
        }
        Ok(Pick {
            tool: idx.map(|i| cands[i].name.clone()),
            confidence: conf,
            ranked,
            engine: format!("llm:{}", c.model),
            note: Some("LLM self-reported confidence is not calibrated".into()),
        })
    }

    pub fn soro_http_pick(c: &SoroHttpConfig, request: &str, cands: &[Candidate]) -> anyhow::Result<Pick> {
        let url = format!("{}/route", c.url.trim_end_matches('/'));
        let tools: Vec<Value> = cands
            .iter()
            .map(|t| serde_json::json!({"name": t.name, "description": t.description, "inputSchema": t.input_schema}))
            .collect();
        let resp: Value = ureq::post(&url)
            .timeout(Duration::from_secs(c.timeout_s))
            .send_json(serde_json::json!({"query": request, "tools": tools}))
            .map_err(|e| anyhow::anyhow!("soro-http request to {url} failed: {e}"))?
            .into_json()?;
        let action = resp.get("action").and_then(Value::as_str).unwrap_or("ABSTAIN");
        let tool = resp.get("tool").and_then(Value::as_str).filter(|_| action != "ABSTAIN").map(str::to_string);
        let mut ranked: Vec<(String, f32)> = resp
            .get("scores")
            .and_then(Value::as_object)
            .map(|m| m.iter().filter_map(|(k, v)| Some((k.clone(), v.as_f64()? as f32))).collect())
            .unwrap_or_default();
        ranked.retain(|(k, _)| k != "__abstain__");
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
        Ok(Pick {
            tool,
            confidence: resp.get("confidence").and_then(Value::as_f64).unwrap_or(0.0) as f32,
            ranked,
            engine: "soro-http".into(),
            note: resp.get("reason").and_then(Value::as_str).map(str::to_string),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_model_replies() {
        assert_eq!(parse_llm_choice(r#"{"tool": 2, "confidence": 0.9}"#, 5).unwrap(), (Some(2), 0.9));
        assert_eq!(parse_llm_choice("```json\n{\"tool\": null, \"confidence\": 0.8}\n```", 5).unwrap(), (None, 0.8));
        assert_eq!(parse_llm_choice(r#"Sure! {"tool": "1", "confidence": 2}"#, 5).unwrap(), (Some(1), 1.0));
        assert!(parse_llm_choice(r#"{"tool": 9, "confidence": 0.9}"#, 5).is_err());
        assert!(parse_llm_choice("I think tool 2", 5).is_err());
    }

    #[test]
    fn handles_reasoning_models() {
        let r = "<think>The user wants commits. Maybe {\"tool\": 0}? No, tool 3 fits.</think>\n{\"tool\": 3, \"confidence\": 0.8}";
        assert_eq!(parse_llm_choice(r, 5).unwrap(), (Some(3), 0.8));
        assert!(parse_llm_choice("<think>still thinking {\"tool\": 1, \"confidence\": 0.9}", 5).is_err()); // cut off mid-thought
        let r = "Format: {\"tool\": <n>}. Answer: {\"tool\": 4, \"confidence\": 0.6, \"why\": \"has {braces} in it\"}";
        assert_eq!(parse_llm_choice(r, 5).unwrap(), (Some(4), 0.6));
    }

    #[test]
    fn engine_config_parses_from_toml() {
        let c: EngineConfig = toml_like(r#"{"engine":"llm","base_url":"http://localhost:11434/v1","model":"qwen3:8b"}"#);
        assert_eq!(c.name(), "llm:qwen3:8b");
        let c: EngineConfig = toml_like(r#"{"engine":"soro-http","url":"http://127.0.0.1:8765"}"#);
        assert_eq!(c.name(), "soro-http");
    }
    fn toml_like(j: &str) -> EngineConfig {
        serde_json::from_str(j).unwrap()
    }
}
