//! Routing. v0.3 ships only the model-free BM25 shortlist; the Soro-Kev reranker plugs in behind
//! [`Reranker`] once the R1 gate picks a runtime (ort / candle / llama.cpp, or a CPU cross-encoder).

use std::collections::HashMap;

use soro_core::ToolCard;

pub trait Reranker {
    /// Scores for `tools` given the request, same order, higher is better.
    fn score(&self, request: &str, tools: &[&ToolCard]) -> Vec<f32>;
}

fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() > 1)
        .map(|t| t.to_lowercase())
        .collect()
}

fn doc_text(t: &ToolCard) -> String {
    // Split snake_case / camelCase names into words so "create_issue" matches "create an issue".
    let name = t.name.replace(['_', '-', '.'], " ");
    format!("{} {} {} {}", t.server, name, t.description, t.input_schema)
}

/// Okapi BM25 over tool cards (k1 = 1.2, b = 0.75).
pub struct Bm25 {
    docs: Vec<Vec<String>>,
    df: HashMap<String, usize>,
    avg_len: f32,
}

impl Bm25 {
    pub fn new(tools: &[ToolCard]) -> Self {
        Self::from_texts(&tools.iter().map(doc_text).collect::<Vec<_>>())
    }

    /// BM25 over arbitrary passages (document corpora for citation grounding).
    pub fn from_texts(texts: &[String]) -> Self {
        let docs: Vec<Vec<String>> = texts.iter().map(|t| tokens(t)).collect();
        let mut df = HashMap::new();
        for d in &docs {
            let mut seen: Vec<&String> = d.iter().collect();
            seen.sort();
            seen.dedup();
            for t in seen {
                *df.entry(t.clone()).or_insert(0) += 1;
            }
        }
        let avg_len = docs.iter().map(Vec::len).sum::<usize>() as f32 / docs.len().max(1) as f32;
        Self { docs, df, avg_len }
    }

    pub fn scores(&self, query: &str) -> Vec<f32> {
        let n = self.docs.len() as f32;
        let q = tokens(query);
        self.docs
            .iter()
            .map(|d| {
                let len = d.len() as f32;
                q.iter()
                    .map(|term| {
                        let tf = d.iter().filter(|t| *t == term).count() as f32;
                        if tf == 0.0 {
                            return 0.0;
                        }
                        let df = *self.df.get(term).unwrap_or(&0) as f32;
                        let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                        idf * tf * 2.2 / (tf + 1.2 * (1.0 - 0.75 + 0.75 * len / self.avg_len.max(1.0)))
                    })
                    .sum()
            })
            .collect()
    }

    /// Indices of the top `k` tools, best first.
    pub fn shortlist(&self, query: &str, k: usize) -> Vec<usize> {
        let s = self.scores(query);
        let mut idx: Vec<usize> = (0..s.len()).collect();
        idx.sort_by(|a, b| s[*b].total_cmp(&s[*a]).then(a.cmp(b)));
        idx.truncate(k);
        idx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shortlist_ranks_relevant_tool_first() {
        let mk = |s: &str, n: &str, d: &str| ToolCard::from_mcp(s, &json!({"name":n,"description":d})).unwrap();
        let tools = vec![
            mk("github", "create_issue", "Create a new issue in a repository"),
            mk("fs", "read_file", "Read the contents of a file"),
            mk("slack", "post_message", "Post a message to a channel"),
        ];
        let bm = Bm25::new(&tools);
        assert_eq!(bm.shortlist("open an issue on the repo", 1), vec![0]);
        assert_eq!(bm.shortlist("send a message to #general channel", 1), vec![2]);
    }
}

pub mod engine;
pub mod gate;
pub mod router;

#[cfg(feature = "embed")]
pub mod embed;
