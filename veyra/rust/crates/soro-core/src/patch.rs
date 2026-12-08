//! `apply_patch`: the patch format OpenAI models (Codex, GPT-4.1/5, gpt-oss) are trained to emit for
//! file edits. The program usually does not exist in a task container, so the harness implements it
//! (as Codex CLI does). Format:
//!
//! ```text
//! *** Begin Patch
//! *** Add File: path/new.txt
//! +line
//! *** Update File: path/old.py
//! *** Move to: path/renamed.py        (optional)
//! @@ optional anchor text
//!  context line
//! -removed line
//! +added line
//! *** Delete File: path/gone.txt
//! *** End Patch
//! ```
//! Hunks are located by their context + removed lines: exact match first, then ignoring trailing
//! whitespace, then ignoring all surrounding whitespace.

use anyhow::{bail, Context, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    Add { path: String, content: String },
    Delete { path: String },
    Update { path: String, move_to: Option<String>, hunks: Vec<Hunk> },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Hunk {
    pub anchor: Option<String>,
    /// (' ' | '-' | '+', text)
    pub lines: Vec<(char, String)>,
}

/// The patch text of an `apply_patch` shell command, if the command is one: `apply_patch <<'EOF' ... EOF`,
/// `apply_patch "<patch>"`, or a bare `*** Begin Patch` body piped in.
pub fn extract_from_command(cmd: &str) -> Option<String> {
    let t = cmd.trim_start();
    let rest = t.strip_prefix("apply_patch").or_else(|| t.strip_prefix("applypatch"))?;
    if let Some(pos) = rest.find("<<") {
        let after = &rest[pos + 2..];
        let first_line_end = after.find('\n')?;
        let marker = after[..first_line_end].trim().trim_matches(|c| c == '\'' || c == '"' || c == '-').trim().to_string();
        let body = &after[first_line_end + 1..];
        let end = body.lines().position(|l| l.trim() == marker).unwrap_or(body.lines().count());
        return Some(body.lines().take(end).collect::<Vec<_>>().join("\n"));
    }
    let r = rest.trim();
    let unq = r.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')).or_else(|| r.strip_prefix('"').and_then(|x| x.strip_suffix('"')));
    unq.or(Some(r)).filter(|b| b.contains("*** Begin Patch")).map(str::to_string)
}

pub fn parse(text: &str) -> Result<Vec<PatchOp>> {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.iter().position(|l| l.trim() == "*** Begin Patch").context("patch has no `*** Begin Patch` line")?;
    let mut ops = Vec::new();
    let mut i = start + 1;
    while i < lines.len() {
        let l = lines[i];
        if l.trim() == "*** End Patch" {
            return Ok(ops);
        }
        if let Some(p) = l.strip_prefix("*** Add File: ") {
            let mut content = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].starts_with("*** ") {
                content.push(lines[i].strip_prefix('+').unwrap_or(lines[i]));
                i += 1;
            }
            let mut c = content.join("\n");
            c.push('\n');
            ops.push(PatchOp::Add { path: p.trim().into(), content: c });
            continue;
        }
        if let Some(p) = l.strip_prefix("*** Delete File: ") {
            ops.push(PatchOp::Delete { path: p.trim().into() });
            i += 1;
            continue;
        }
        if let Some(p) = l.strip_prefix("*** Update File: ") {
            let mut move_to = None;
            let mut hunks: Vec<Hunk> = Vec::new();
            i += 1;
            if i < lines.len() {
                if let Some(m) = lines[i].strip_prefix("*** Move to: ") {
                    move_to = Some(m.trim().to_string());
                    i += 1;
                }
            }
            let mut cur = Hunk::default();
            while i < lines.len() && !(lines[i].starts_with("*** ") && !lines[i].starts_with("*** End of File")) {
                let x = lines[i];
                if let Some(a) = x.strip_prefix("@@") {
                    if !cur.lines.is_empty() {
                        hunks.push(std::mem::take(&mut cur));
                    }
                    let a = a.trim();
                    cur.anchor = (!a.is_empty()).then(|| a.to_string());
                } else if x.starts_with("*** End of File") {
                } else if let Some(c) = x.chars().next().filter(|c| matches!(c, ' ' | '-' | '+')) {
                    cur.lines.push((c, x[1..].to_string()));
                } else {
                    cur.lines.push((' ', x.to_string())); // context line missing its leading space
                }
                i += 1;
            }
            if !cur.lines.is_empty() {
                hunks.push(cur);
            }
            ops.push(PatchOp::Update { path: p.trim().into(), move_to, hunks });
            continue;
        }
        if l.trim().is_empty() {
            i += 1;
            continue;
        }
        bail!("unexpected line in patch: {l:?}");
    }
    Ok(ops) // tolerate a missing `*** End Patch`
}

fn find(hay: &[&str], needle: &[String], from: usize, norm: fn(&str) -> String) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(hay.len()));
    }
    let n: Vec<String> = needle.iter().map(|s| norm(s)).collect();
    (from..=hay.len().saturating_sub(needle.len())).find(|&s| hay[s..s + needle.len()].iter().zip(&n).all(|(a, b)| norm(a) == *b))
}

/// Apply hunks to file content.
pub fn apply_hunks(content: &str, hunks: &[Hunk]) -> Result<String> {
    let trailing_nl = content.ends_with('\n') || content.is_empty();
    let mut lines: Vec<String> = content.lines().map(str::to_string).collect();
    let mut cursor = 0;
    for (k, h) in hunks.iter().enumerate() {
        let old: Vec<String> = h.lines.iter().filter(|(c, _)| *c != '+').map(|(_, s)| s.clone()).collect();
        let new: Vec<String> = h.lines.iter().filter(|(c, _)| *c != '-').map(|(_, s)| s.clone()).collect();
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        let mut from = cursor;
        if let Some(a) = &h.anchor {
            if let Some(p) = refs.iter().skip(cursor).position(|l| l.contains(a.as_str())) {
                from = cursor + p;
            }
        }
        let norms: [fn(&str) -> String; 3] = [|s| s.to_string(), |s| s.trim_end().to_string(), |s| s.trim().to_string()];
        let at = norms
            .iter()
            .find_map(|nf| find(&refs, &old, from, *nf).or_else(|| find(&refs, &old, 0, *nf)))
            .with_context(|| format!("hunk {} does not match the file (looked for: {:?})", k + 1, old.iter().take(3).collect::<Vec<_>>()))?;
        lines.splice(at..at + old.len(), new.iter().cloned());
        cursor = at + new.len();
    }
    let mut out = lines.join("\n");
    if trailing_nl && !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

/// Apply a parsed patch through file callbacks (so it works locally and inside a container).
/// Returns a Codex-style summary ("A path", "M path", "D path").
pub fn apply(
    ops: &[PatchOp],
    read: &mut dyn FnMut(&str) -> Option<String>,
    write: &mut dyn FnMut(&str, &str) -> Result<()>,
    delete: &mut dyn FnMut(&str) -> Result<()>,
) -> Result<Vec<String>> {
    // Validate every update before writing anything (all-or-nothing for content errors).
    let mut planned: Vec<(String, Option<String>, Option<String>)> = Vec::new(); // (path, new content or None=delete, moved-from)
    for op in ops {
        match op {
            PatchOp::Add { path, content } => planned.push((path.clone(), Some(content.clone()), None)),
            PatchOp::Delete { path } => {
                if read(path).is_none() {
                    bail!("cannot delete {path}: file not found");
                }
                planned.push((path.clone(), None, None));
            }
            PatchOp::Update { path, move_to, hunks } => {
                let cur = read(path).with_context(|| format!("cannot update {path}: file not found"))?;
                let new = apply_hunks(&cur, hunks).with_context(|| format!("in {path}"))?;
                match move_to {
                    Some(dst) => planned.push((dst.clone(), Some(new), Some(path.clone()))),
                    None => planned.push((path.clone(), Some(new), None)),
                }
            }
        }
    }
    let mut summary = Vec::new();
    for (path, content, moved_from) in planned {
        match content {
            Some(c) => {
                let existed = read(&path).is_some();
                write(&path, &c)?;
                if let Some(src) = &moved_from {
                    delete(src)?;
                }
                summary.push(format!("{} {path}", if existed || moved_from.is_some() { "M" } else { "A" }));
            }
            None => {
                delete(&path)?;
                summary.push(format!("D {path}"));
            }
        }
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    const COQ: &str = "Theorem plus_comm : forall n m : nat, n + m = m + n.\nProof.\n  intros n m.\n  induction n as [|n' IHn'].\n  - simpl.\n    (* Need to handle the base case *)\n    admit.\n  - simpl.\n    admit.\nQed.\n";

    #[test]
    fn extracts_and_applies_a_codex_patch() {
        let cmd = "apply_patch <<'PATCH'\n*** Begin Patch\n*** Update File: plus_comm.v\n@@\n   induction n as [|n' IHn'].\n   - simpl.\n-    (* Need to handle the base case *)\n-    admit.\n+    rewrite <- plus_n_O.\n+    reflexivity.\n*** Add File: notes.txt\n+hello\n*** End Patch\nPATCH";
        let body = extract_from_command(cmd).unwrap();
        let ops = parse(&body).unwrap();
        assert_eq!(ops.len(), 2);
        let mut fs: HashMap<String, String> = HashMap::from([("plus_comm.v".to_string(), COQ.to_string())]);
        let snapshot = fs.clone();
        let mut read = |p: &str| snapshot.get(p).cloned();
        let mut writes: Vec<(String, String)> = vec![];
        let summary = apply(&ops, &mut read, &mut |p, c| { writes.push((p.into(), c.into())); Ok(()) }, &mut |_| Ok(())).unwrap();
        assert_eq!(summary, vec!["M plus_comm.v", "A notes.txt"]);
        for (p, c) in writes {
            fs.insert(p, c);
        }
        assert!(fs["plus_comm.v"].contains("    rewrite <- plus_n_O.\n    reflexivity.\n  - simpl.\n    admit.\nQed.\n"));
        assert!(!fs["plus_comm.v"].contains("base case"));
        assert_eq!(fs["notes.txt"], "hello\n");
    }

    #[test]
    fn whitespace_tolerant_match_and_clear_errors() {
        let h = Hunk { anchor: None, lines: vec![(' ', "Proof.".into()), ('-', "intros n m.".into()), ('+', "intros.".into())] };
        let out = apply_hunks(COQ, &[h]).unwrap();
        assert!(out.contains("intros.") && !out.contains("intros n m."));
        let bad = Hunk { anchor: None, lines: vec![('-', "no such line".into())] };
        assert!(apply_hunks(COQ, &[bad]).unwrap_err().to_string().contains("does not match"));
        assert!(extract_from_command("ls -la").is_none());
        assert!(parse("nothing").is_err());
    }
}
