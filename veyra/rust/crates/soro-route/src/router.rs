//! Shortlist -> engine -> gate.
//!
//! Shortlist: MiniLM top-k when built with `embed` and the model is found (SoroBench v0 R@16 96.7%),
//! else BM25 (R@16 86.7%). The model loads lazily on first use, and tool embeddings are cached on
//! disk keyed by the hash of each tool card, so only new or changed tools are embedded.

use std::path::PathBuf;
#[cfg(feature = "embed")]
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use soro_core::{SideEffect, ToolCard};

use crate::engine::{Candidate, EngineConfig};
use crate::gate::{decide, Decision, GateConfig, Pick};
use crate::Bm25;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouterConfig {
    /// Shortlist size handed to the engine.
    #[serde(default = "d_k")]
    pub k: usize,
    /// Folder with the MiniLM model (model.safetensors, tokenizer.json, config.json). Default: HF cache.
    #[serde(default)]
    pub model_dir: Option<PathBuf>,
    /// Where tool embeddings are cached.
    #[serde(default = "d_cache")]
    pub embed_cache: PathBuf,
    #[serde(flatten, default)]
    pub engine: EngineConfig,
    #[serde(default)]
    pub gate: GateConfig,
}
fn d_k() -> usize {
    16
}
fn d_cache() -> PathBuf {
    PathBuf::from(".soro/embeddings.json")
}
impl Default for RouterConfig {
    fn default() -> Self {
        Self { k: d_k(), model_dir: None, embed_cache: d_cache(), engine: EngineConfig::Embed, gate: GateConfig::default() }
    }
}

pub struct RouteTool {
    pub name: String,
    pub card: ToolCard,
    pub effect: SideEffect,
}

#[derive(Debug, Serialize)]
pub struct RouteResult {
    pub shortlist_stage: &'static str,
    pub shortlist: Vec<(String, f32)>,
    pub pick: Pick,
    pub decision: Decision,
}

#[cfg(feature = "embed")]
struct Dense {
    emb: crate::embed::Embedder,
    tools: Vec<Vec<f32>>,
}

pub struct Router {
    pub cfg: RouterConfig,
    tools: Vec<RouteTool>,
    bm25: Bm25,
    #[cfg(feature = "embed")]
    dense: OnceLock<Option<Dense>>,
}

impl Router {
    pub fn new(cfg: RouterConfig, tools: Vec<RouteTool>) -> Self {
        let cards: Vec<ToolCard> = tools.iter().map(|t| t.card.clone()).collect();
        Self {
            cfg,
            bm25: Bm25::new(&cards),
            tools,
            #[cfg(feature = "embed")]
            dense: OnceLock::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    #[cfg(feature = "embed")]
    fn dense(&self) -> Option<&Dense> {
        self.dense
            .get_or_init(|| match self.load_dense() {
                Ok(d) => Some(d),
                Err(e) => {
                    eprintln!("soro: MiniLM shortlist unavailable, using BM25: {e:#}");
                    None
                }
            })
            .as_ref()
    }

    #[cfg(feature = "embed")]
    fn load_dense(&self) -> anyhow::Result<Dense> {
        use crate::embed::{card_text, locate_model, Embedder};
        let emb = Embedder::load(&locate_model(self.cfg.model_dir.as_deref())?)?;
        let texts: Vec<String> = self.tools.iter().map(|t| card_text(&t.card.server, &t.card.name, &t.card.description)).collect();
        let keys: Vec<String> = texts.iter().map(|t| soro_core::tool::sha256_hex(t.as_bytes())).collect();
        let mut cache: std::collections::HashMap<String, Vec<f32>> = std::fs::read_to_string(&self.cfg.embed_cache)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let missing: Vec<usize> = (0..texts.len()).filter(|&i| !cache.contains_key(&keys[i])).collect();
        if !missing.is_empty() {
            let new = emb.embed(&missing.iter().map(|&i| texts[i].clone()).collect::<Vec<_>>())?;
            for (i, v) in missing.iter().zip(new) {
                cache.insert(keys[*i].clone(), v);
            }
            if let Some(dir) = self.cfg.embed_cache.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&self.cfg.embed_cache, serde_json::to_string(&cache)?);
        }
        let tools = keys.iter().map(|k| cache[k].clone()).collect();
        Ok(Dense { emb, tools })
    }

    /// Top-k tools for a request, with the stage that produced them.
    pub fn shortlist(&self, request: &str, k: usize) -> (&'static str, Vec<(usize, f32)>) {
        #[cfg(feature = "embed")]
        if let Some(d) = self.dense() {
            if let Ok(mut q) = d.emb.embed(&[request.to_string()]) {
                let q = q.remove(0);
                let mut s: Vec<(usize, f32)> = d.tools.iter().enumerate().map(|(i, v)| (i, crate::embed::dot(&q, v))).collect();
                s.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                s.truncate(k);
                return ("minilm", s);
            }
        }
        let scores = self.bm25.scores(request);
        ("bm25", self.bm25.shortlist(request, k).into_iter().map(|i| (i, scores[i])).collect())
    }

    pub fn candidates(&self, request: &str, k: usize) -> (&'static str, Vec<Candidate>) {
        let (stage, sl) = self.shortlist(request, k);
        let c = sl
            .into_iter()
            .map(|(i, score)| Candidate {
                name: self.tools[i].name.clone(),
                description: self.tools[i].card.description.clone(),
                input_schema: self.tools[i].card.input_schema.clone(),
                score,
            })
            .collect();
        (stage, c)
    }

    pub fn tool(&self, name: &str) -> Option<&RouteTool> {
        self.tools.iter().find(|t| t.name == name)
    }

    pub fn route(&self, request: &str) -> anyhow::Result<RouteResult> {
        let (stage, cands) = self.candidates(request, self.cfg.k);
        // A slow, down or misbehaving engine never blocks or decides alone: fall back to the MiniLM
        // ranking with confidence 0, which the gate turns into ASK (or ABSTAIN with no candidates).
        let pick = match self.cfg.engine.pick(request, &cands) {
            Ok(p) => p,
            Err(e) if !matches!(self.cfg.engine, EngineConfig::Embed) => Pick {
                tool: cands.first().map(|c| c.name.clone()),
                confidence: 0.0,
                ranked: cands.iter().map(|c| (c.name.clone(), c.score)).collect(),
                engine: format!("{} -> fallback:embed", self.cfg.engine.name()),
                note: Some(format!("engine failed: {e:#}")),
            },
            Err(e) => return Err(e),
        };
        let effect = |n: &str| self.tool(n).map(|t| t.effect).unwrap_or(SideEffect::Unknown);
        let decision = decide(&pick, effect, &self.cfg.gate);
        Ok(RouteResult { shortlist_stage: stage, shortlist: cands.iter().map(|c| (c.name.clone(), c.score)).collect(), pick, decision })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_config_defaults() {
        let c = router_config(None).unwrap();
        assert_eq!(c.k, 16);
        assert!(matches!(c.engine, EngineConfig::Embed));
        let c = router_config(Some(&serde_json::json!({"embed_cache": "x.json", "gate": {"exec_p": 0.8}}))).unwrap();
        assert!(matches!(c.engine, EngineConfig::Embed));
        assert_eq!(c.gate.exec_p, 0.8);
        let c = router_config(Some(&serde_json::json!({"engine": "llm", "base_url": "http://h/v1", "model": "m"}))).unwrap();
        assert_eq!(c.engine.name(), "llm:m");
    }
}

/// Parse `[router]` from soro.toml (kept as raw TOML in soro-core so core does not depend on routing).
pub fn router_config(raw: Option<&Value>) -> anyhow::Result<RouterConfig> {
    let mut v = raw.cloned().unwrap_or_else(|| serde_json::json!({}));
    if let Value::Object(m) = &mut v {
        m.entry("engine").or_insert_with(|| "embed".into()); // internally tagged: default needs the tag
    }
    Ok(serde_json::from_value(v)?)
}
