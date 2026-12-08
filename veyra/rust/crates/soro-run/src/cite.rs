//! Citation grounding for document tasks (Harvey LAB style): every quotation in a deliverable must
//! appear verbatim in the source corpus, and every cited document must exist. Matching is
//! deterministic (case, whitespace, quote and dash styles normalised; words unchanged). Retrieval of
//! the nearest passage for a failed quote uses the Rust BM25 index, reranked by MiniLM when the
//! `embed` feature and model are available, so the agent is told where the real text is.

use std::path::Path;

use serde::{Deserialize, Serialize};
use soro_route::Bm25;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DocumentsConfig {
    /// Directory of source documents as text (.txt/.md/...); `.docx`-derived text sidecars work too.
    pub corpus_dir: Option<std::path::PathBuf>,
    /// Shortest quotation (in words) that is checked; shorter quoted terms are usually defined terms.
    pub min_quote_words: usize,
    /// How many times the gate may send the agent back to fix citations.
    pub max_rejections: u32,
    /// Check citations even when the task does not ask for quotes.
    pub always: bool,
}

impl Default for DocumentsConfig {
    fn default() -> Self {
        Self { corpus_dir: None, min_quote_words: 6, max_rejections: 2, always: false }
    }
}

pub struct Corpus {
    docs: Vec<(String, String)>,      // (file name, normalised text)
    passages: Vec<(usize, String)>,   // (doc index, original passage text)
    bm25: Bm25,
}

#[derive(Debug, Clone, Serialize)]
pub struct CiteFailure {
    pub quote: String,
    pub kind: &'static str, // "quote_not_found" | "document_not_found"
    /// Closest real passage, to show the agent: (document, text).
    pub nearest: Option<(String, String)>,
}

const TEXT_EXT: &[&str] = &["txt", "md", "markdown", "csv", "tsv", "json", "eml", "html", "htm", "xml", "rtf", "log", "yaml", "yml"];

pub fn normalize(s: &str) -> String {
    let mapped: String = s
        .chars()
        .map(|c| match c {
            '\u{2018}' | '\u{2019}' | '\u{201B}' | '`' => '\'',
            '\u{201C}' | '\u{201D}' | '\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' => '-',
            '\u{00A0}' => ' ',
            c => c,
        })
        .collect::<String>()
        .to_lowercase();
    mapped.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl Corpus {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let mut docs = Vec::new();
        for (rel, _) in soro_core::obs::walk(dir) {
            let ext = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
            if !TEXT_EXT.contains(&ext.as_str()) {
                continue;
            }
            if let Ok(t) = std::fs::read_to_string(dir.join(&rel)) {
                docs.push((rel, t));
            }
        }
        Ok(Self::from_docs(docs))
    }

    pub fn from_docs(raw: Vec<(String, String)>) -> Self {
        let mut passages = Vec::new();
        for (i, (_, text)) in raw.iter().enumerate() {
            let words: Vec<&str> = text.split_whitespace().collect();
            let mut start = 0;
            while start < words.len() {
                passages.push((i, words[start..(start + 60).min(words.len())].join(" ")));
                start += 30;
            }
        }
        let bm25 = Bm25::from_texts(&passages.iter().map(|p| p.1.clone()).collect::<Vec<_>>());
        Self { docs: raw.into_iter().map(|(n, t)| (n, normalize(&t))).collect(), passages, bm25 }
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    pub fn contains_verbatim(&self, quote: &str) -> bool {
        let q = normalize(quote.trim_matches(|c: char| c.is_whitespace() || ".,;:…".contains(c)));
        // An elided quotation ("A ... B") is verbatim if each part is, in order, in one document.
        let parts: Vec<&str> = q.split("...").flat_map(|p| p.split('…')).map(str::trim).filter(|p| !p.is_empty()).collect();
        self.docs.iter().any(|(_, d)| {
            let mut from = 0;
            parts.iter().all(|p| match d[from..].find(p) {
                Some(i) => {
                    from += i + p.len();
                    true
                }
                None => false,
            })
        })
    }

    fn has_document(&self, cited: &str) -> bool {
        let stem = |s: &str| {
            let base = s.rsplit(['/', '\\']).next().unwrap_or(s).to_ascii_lowercase();
            base.split('.').next().unwrap_or("").to_string()
        };
        let c = stem(cited);
        !c.is_empty() && self.docs.iter().any(|(n, _)| stem(n) == c)
    }

    pub fn nearest(&self, quote: &str) -> Option<(String, String)> {
        let scores = self.bm25.scores(quote);
        let mut idx: Vec<usize> = (0..scores.len()).filter(|i| scores[*i] > 0.0).collect();
        idx.sort_by(|a, b| scores[*b].total_cmp(&scores[*a]));
        idx.truncate(10);
        #[cfg(feature = "embed")]
        if idx.len() > 1 {
            if let Some(best) = minilm_rerank(quote, &idx.iter().map(|i| self.passages[*i].1.clone()).collect::<Vec<_>>()) {
                idx.swap(0, best);
            }
        }
        idx.first().map(|i| {
            let (d, text) = &self.passages[*i];
            (self.docs[*d].0.clone(), text.clone())
        })
    }

    /// Check a deliverable: quotations of at least `min_words` words, and cited document names.
    pub fn verify(&self, text: &str, min_words: usize) -> (usize, Vec<CiteFailure>) {
        let mut failures = Vec::new();
        let quotes = extract_quotes(text, min_words);
        for q in &quotes {
            if !self.contains_verbatim(q) {
                failures.push(CiteFailure { quote: q.clone(), kind: "quote_not_found", nearest: self.nearest(q) });
            }
        }
        let cited = cited_documents(text);
        for d in &cited {
            if !self.has_document(d) {
                failures.push(CiteFailure { quote: d.clone(), kind: "document_not_found", nearest: None });
            }
        }
        (quotes.len() + cited.len(), failures)
    }
}

#[cfg(feature = "embed")]
fn minilm_rerank(query: &str, passages: &[String]) -> Option<usize> {
    use std::sync::OnceLock;
    static EMB: OnceLock<Option<soro_route::embed::Embedder>> = OnceLock::new();
    let emb = EMB.get_or_init(|| soro_route::embed::locate_model(None).ok().and_then(|d| soro_route::embed::Embedder::load(&d).ok()));
    let emb = emb.as_ref()?;
    let mut texts = vec![query.to_string()];
    texts.extend(passages.iter().cloned());
    let v = emb.embed(&texts).ok()?;
    (1..v.len()).max_by(|a, b| soro_route::embed::dot(&v[0], &v[*a]).total_cmp(&soro_route::embed::dot(&v[0], &v[*b]))).map(|i| i - 1)
}

/// Quoted spans ("…", “…”) and `> ` block quotes with at least `min_words` words.
pub fn extract_quotes(text: &str, min_words: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |q: &str| {
        let q = q.trim();
        if q.split_whitespace().count() >= min_words && !out.iter().any(|o| o == q) {
            out.push(q.to_string());
        }
    };
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let close = match chars[i] {
            '"' => Some('"'),
            '\u{201C}' => Some('\u{201D}'),
            _ => None,
        };
        if let Some(cl) = close {
            if let Some(j) = chars[i + 1..].iter().position(|c| *c == cl || (cl == '"' && *c == '\u{201D}')) {
                let q: String = chars[i + 1..i + 1 + j].iter().collect();
                if !q.contains('\n') || q.split_whitespace().count() > 12 {
                    push(&q);
                }
                i += j + 2;
                continue;
            }
        }
        i += 1;
    }
    for line in text.lines() {
        if let Some(q) = line.trim_start().strip_prefix("> ") {
            push(q.trim_matches(|c| c == '"' || c == '\u{201C}' || c == '\u{201D}'));
        }
    }
    out
}

/// Document names the deliverable cites, e.g. "(Source: lease_agreement.pdf)", "per Exhibit_B.docx".
pub fn cited_documents(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || "()[]{},;\"'“”".contains(c)) {
        let t = tok.trim_end_matches(['.', ':']);
        let lower = t.to_ascii_lowercase();
        if [".pdf", ".docx", ".doc", ".xlsx", ".pptx", ".eml", ".msg", ".txt"].iter().any(|e| lower.ends_with(e)) && t.len() > 4 && !out.contains(&t.to_string()) {
            out.push(t.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus() -> Corpus {
        Corpus::from_docs(vec![
            ("lease.docx.txt".into(), "Section 4.2. The Tenant shall pay rent on the first business day of each month.\nSection 9. Either party may terminate on ninety (90) days\u{2019} written notice.".into()),
            ("email_01.eml".into(), "From: Ann\nThe landlord agreed to waive the late fee for March only.".into()),
        ])
    }

    #[test]
    fn verbatim_quotes_pass_and_fabricated_ones_fail_with_the_nearest_passage() {
        let c = corpus();
        let memo = "Under the lease, \u{201C}the Tenant shall pay rent on the first business day of each month\u{201D} (lease.docx). \
                    It also says \"either party may terminate on ninety (90) days' written notice\". \
                    The landlord wrote that \"the late fee is waived for the entire year going forward\" (email_01.eml). \
                    See also Exhibit_Z.pdf.";
        let (checked, fails) = c.verify(memo, 6);
        assert_eq!(checked, 6);
        assert_eq!(fails.len(), 2, "{fails:?}");
        assert_eq!(fails[0].kind, "quote_not_found");
        assert_eq!(fails[0].nearest.as_ref().unwrap().0, "email_01.eml");
        assert_eq!(fails[1].kind, "document_not_found");
        assert_eq!(fails[1].quote, "Exhibit_Z.pdf");
    }

    #[test]
    fn elided_quotes_and_short_terms() {
        let c = corpus();
        assert!(c.contains_verbatim("The Tenant shall pay rent ... of each month."));
        assert!(!c.contains_verbatim("The Tenant shall pay rent ... every other week"));
        assert!(extract_quotes("the \"Premises\" and \"Effective Date\"", 6).is_empty());
        assert_eq!(extract_quotes("> The landlord agreed to waive the late fee", 6).len(), 1);
    }
}
