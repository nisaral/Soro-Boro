//! Acceptance contract: what a finished task must satisfy, extracted deterministically from the task
//! text before turn 1. The verification gate checks every item before the agent is allowed to stop.

use serde::Serialize;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Contract {
    /// Files the task says must exist at the end (as written in the task: absolute or relative).
    pub files: Vec<String>,
    /// Commands the task names as the way to check the work (e.g. `make test`, `pytest -q`).
    pub commands: Vec<String>,
    /// Literal strings the task says must appear in output or a file (quoted after "print"/"output"/"contain").
    pub outputs: Vec<String>,
    /// The task asks for citations / quotes from source documents.
    pub citations_required: bool,
}

const CREATE_VERBS: &[&str] =
    &["create", "write", "save", "produce", "generate", "output to", "should exist", "must exist", "put", "store", "emit", "export", "named", "called"];
const CHECK_PREFIXES: &[&str] = &[
    "pytest", "python", "python3", "make", "cargo ", "npm ", "npx ", "pnpm ", "yarn ", "go test", "go build", "bash ", "sh ", "./", "node ",
    "gcc", "g++", "javac", "java ", "mvn", "gradle", "ctest", "tox", "uv run", "ruby ", "rspec", "php ",
];

fn looks_like_path(t: &str) -> bool {
    let t = t.trim_matches(|c: char| "`'\"(),;:".contains(c)).trim_end_matches('.');
    if t.len() < 3 || t.contains("://") || t.starts_with('-') {
        return false;
    }
    let last = t.rsplit(['/', '\\']).next().unwrap_or(t);
    let has_ext = last.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty() && (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()) && !ext.chars().all(|c| c.is_ascii_digit())
    });
    has_ext || (t.starts_with('/') && t.matches('/').count() >= 2)
}

fn clean_path(t: &str) -> String {
    t.trim_matches(|c: char| "`'\"(),;:".contains(c)).trim_end_matches('.').to_string()
}

pub fn extract(task: &str) -> Contract {
    let mut c = Contract::default();
    let lower = task.to_ascii_lowercase();
    // Files: path-like tokens within 80 characters after a creation verb.
    for verb in CREATE_VERBS {
        let mut from = 0;
        while let Some(i) = lower[from..].find(verb) {
            let start = from + i + verb.len();
            let window: String = task[start..].chars().take(80).collect();
            // "remove the file called x", "do not create x": not a required file.
            // Only the same clause counts: "delete a.txt, then write b.txt" still requires b.txt.
            let clause = lower[..from + i].rsplit([',', ';', '.', '\n']).next().unwrap_or("");
            let before: String = clause.chars().rev().take(40).collect::<String>().chars().rev().collect();
            let negated = ["remove", "delete", "rm ", "unlink", "do not", "don't", "never", "without", "instead of"]
                .iter()
                .any(|n| before.contains(n));
            for tok in window.split_whitespace().take(10) {
                if negated {
                    break;
                }
                if looks_like_path(tok) {
                    let p = clean_path(tok);
                    if !c.files.contains(&p) {
                        c.files.push(p);
                    }
                    break;
                }
            }
            from = start;
        }
    }
    // Commands: backticked spans that start like a build/test command.
    for (i, span) in task.split('`').enumerate() {
        if i % 2 == 1 {
            let s = span.trim();
            if CHECK_PREFIXES.iter().any(|p| s.starts_with(p)) && !c.commands.contains(&s.to_string()) && s.len() < 200 {
                c.commands.push(s.to_string());
            }
        }
    }
    // Required literal output: a quoted string right after print/output/contain/say.
    for key in ["print", "output", "contain", "say", "return", "display"] {
        let mut from = 0;
        while let Some(i) = lower[from..].find(key) {
            let start = from + i + key.len();
            let rest: String = task[start..].chars().take(60).collect();
            if let Some(q) = rest.find(['"', '\'']) {
                if rest[..q].split_whitespace().count() <= 3 {
                    let quote = &rest[q..q + 1];
                    if let Some(end) = rest[q + 1..].find(quote) {
                        let lit = rest[q + 1..q + 1 + end].to_string();
                        if !lit.is_empty() && !looks_like_path(&lit) && !c.outputs.contains(&lit) {
                            c.outputs.push(lit);
                        }
                    }
                }
            }
            from = start;
        }
    }
    c.citations_required = ["cite", "citation", "quote", "verbatim", "pinpoint", "with references to the documents"]
        .iter()
        .any(|k| lower.contains(k));
    c
}

impl Contract {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.commands.is_empty() && self.outputs.is_empty() && !self.citations_required
    }

    pub fn describe(&self) -> String {
        let mut v = Vec::new();
        if !self.files.is_empty() {
            v.push(format!("files that must exist: {}", self.files.join(", ")));
        }
        if !self.commands.is_empty() {
            v.push(format!("checks named by the task: {}", self.commands.join(" ; ")));
        }
        if !self.outputs.is_empty() {
            v.push(format!("required literal output: {}", self.outputs.iter().map(|o| format!("{o:?}")).collect::<Vec<_>>().join(", ")));
        }
        if self.citations_required {
            v.push("every quotation must appear verbatim in the source documents".into());
        }
        if v.is_empty() {
            "no explicit acceptance criteria found in the task".into()
        } else {
            v.join("\n")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_files_commands_outputs_and_citations() {
        let c = extract(
            "Fix the build so that `make test` passes, then write the result to /app/out/result.txt. \
             The program should print \"ALL OK\". Do not touch README.md.",
        );
        assert_eq!(c.files, vec!["/app/out/result.txt"]);
        assert_eq!(c.commands, vec!["make test"]);
        assert_eq!(c.outputs, vec!["ALL OK"]);
        assert!(!c.citations_required);
        let d = extract("Draft a memo saved as memo.docx and quote the indemnity clause verbatim.");
        assert_eq!(d.files, vec!["memo.docx"]);
        assert!(d.citations_required);
        assert!(extract("How many lines are in data.csv? Answer with a number.").files.is_empty());
        assert!(extract("Version 1.2.3 of the lib").files.is_empty());
        assert!(extract("Remove the file called tmp.log and do not create cache.db.").files.is_empty());
        assert_eq!(extract("Delete old.txt, then write the summary to out/summary.md.").files, vec!["out/summary.md"]);
    }
}
