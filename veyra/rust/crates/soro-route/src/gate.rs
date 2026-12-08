//! Execute / ask / abstain. Router confidence never overrides side-effect policy:
//! a mutating or unannotated tool is never auto-executed, however sure the engine is,
//! unless the user put it in `auto_execute`. (SoroBench v0: Kev-0.8B picks mutations for
//! out-of-catalog requests at p ~ 1.0, so confidence alone is not a safety signal.)

use serde::{Deserialize, Serialize};
use soro_core::SideEffect;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GateConfig {
    /// Minimum engine confidence to auto-execute a read-only tool.
    #[serde(default = "d_exec")]
    pub exec_p: f32,
    /// Exposed tool names allowed to auto-execute even though they mutate.
    #[serde(default)]
    pub auto_execute: Vec<String>,
}
fn d_exec() -> f32 {
    0.95
}
impl Default for GateConfig {
    fn default() -> Self {
        Self { exec_p: d_exec(), auto_execute: Vec::new() }
    }
}

/// What an engine proposes.
#[derive(Debug, Clone, Serialize)]
pub struct Pick {
    /// None = the engine abstained.
    pub tool: Option<String>,
    pub confidence: f32,
    /// Ranked candidates with scores (engine-specific scale), best first.
    pub ranked: Vec<(String, f32)>,
    pub engine: String,
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Decision {
    Execute { tool: String, reason: String },
    Ask { suggested: Option<String>, candidates: Vec<String>, reason: String },
    Abstain { reason: String },
}

pub fn decide(pick: &Pick, effect: impl Fn(&str) -> SideEffect, cfg: &GateConfig) -> Decision {
    let candidates: Vec<String> = pick.ranked.iter().take(3).map(|(n, _)| n.clone()).collect();
    let Some(tool) = &pick.tool else {
        return Decision::Abstain { reason: format!("{} found no tool that fits", pick.engine) };
    };
    let eff = effect(tool);
    let allowed = cfg.auto_execute.iter().any(|t| t == tool);
    if eff != SideEffect::Read && !allowed {
        return Decision::Ask {
            suggested: Some(tool.clone()),
            candidates,
            reason: format!(
                "`{tool}` is {} so it is never auto-executed (confidence {:.2}); confirm first",
                if eff == SideEffect::Mutation { "a mutation" } else { "not annotated read-only" },
                pick.confidence
            ),
        };
    }
    if pick.confidence < cfg.exec_p {
        return Decision::Ask {
            suggested: Some(tool.clone()),
            candidates,
            reason: format!("confidence {:.2} below exec_p {:.2}", pick.confidence, cfg.exec_p),
        };
    }
    Decision::Execute { tool: tool.clone(), reason: format!("{} confidence {:.2}", pick.engine, pick.confidence) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pick(tool: Option<&str>, p: f32) -> Pick {
        Pick { tool: tool.map(Into::into), confidence: p, ranked: vec![], engine: "t".into(), note: None }
    }
    fn eff(n: &str) -> SideEffect {
        if n.starts_with("read") { SideEffect::Read } else if n.starts_with("del") { SideEffect::Mutation } else { SideEffect::Unknown }
    }

    #[test]
    fn mutation_never_auto_executes_even_at_certainty() {
        let c = GateConfig::default();
        assert!(matches!(decide(&pick(Some("delete_entities"), 0.999), eff, &c), Decision::Ask { .. }));
        assert!(matches!(decide(&pick(Some("mystery"), 1.0), eff, &c), Decision::Ask { .. }));
        assert!(matches!(decide(&pick(Some("read_graph"), 0.99), eff, &c), Decision::Execute { .. }));
        assert!(matches!(decide(&pick(Some("read_graph"), 0.5), eff, &c), Decision::Ask { .. }));
        assert!(matches!(decide(&pick(None, 0.9), eff, &c), Decision::Abstain { .. }));
        let allow = GateConfig { auto_execute: vec!["delete_entities".into()], ..Default::default() };
        assert!(matches!(decide(&pick(Some("delete_entities"), 0.99), eff, &allow), Decision::Execute { .. }));
    }
}
