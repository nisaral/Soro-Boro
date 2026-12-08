//! Observation virtualizer for terminal-style agents (`soro run --terminal`).
//!
//! - [`fingerprint`]: one cheap environment probe before turn 1 (cwd tree to depth 3, runtimes on PATH,
//!   task timeout). No process is spawned, so it stays well under 100 ms.
//! - [`FsSnapshot`] / [`FsDelta`]: (size, mtime) snapshots of a workspace and the files created,
//!   modified or deleted by one command.
//! - [`digest`]: long command output is stored in `.soro/obs/<id>.log` and replaced in the model's
//!   context by a compact digest (exit code, duration, filesystem delta, error anchors, head and tail).
//! - [`read_obs`]: the tool the model uses to page or grep a stored observation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{Context, Result};

/// Directories never walked: VCS data, soro's own state, dependency and build caches.
pub const SKIP_DIRS: &[&str] =
    &[".git", ".soro", "node_modules", "target", "__pycache__", ".venv", "venv", ".mypy_cache", ".pytest_cache", ".tox", "dist", "build"];
const MAX_FILES: usize = 50_000;

fn skip(name: &str) -> bool {
    SKIP_DIRS.contains(&name)
}

/// Every regular file under `root` (relative, `/`-separated), skipping [`SKIP_DIRS`]. Capped at 50k files.
pub fn walk(root: &Path) -> Vec<(String, std::fs::Metadata)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                if !skip(&name) {
                    stack.push(e.path());
                }
            } else if ft.is_file() {
                if let (Ok(meta), Ok(rel)) = (e.metadata(), e.path().strip_prefix(root).map(Path::to_path_buf)) {
                    out.push((rel.to_string_lossy().replace('\\', "/"), meta));
                    if out.len() >= MAX_FILES {
                        return out;
                    }
                }
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsSnapshot {
    files: BTreeMap<String, (u64, u128)>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct FsDelta {
    pub created: Vec<String>,
    pub modified: Vec<String>,
    pub deleted: Vec<String>,
}

impl FsSnapshot {
    pub fn take(root: &Path) -> Self {
        let files = walk(root)
            .into_iter()
            .map(|(p, m)| {
                let mt = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
                (p, (m.len(), mt))
            })
            .collect();
        Self { files }
    }

    pub fn delta(&self, after: &FsSnapshot) -> FsDelta {
        let mut d = FsDelta::default();
        for (p, v) in &after.files {
            match self.files.get(p) {
                None => d.created.push(p.clone()),
                Some(old) if old != v => d.modified.push(p.clone()),
                _ => {}
            }
        }
        d.deleted = self.files.keys().filter(|p| !after.files.contains_key(*p)).cloned().collect();
        d
    }

    /// Build from (relative path, size, mtime ns) entries, e.g. listed inside a container.
    pub fn from_entries(entries: impl IntoIterator<Item = (String, u64, u128)>) -> Self {
        Self { files: entries.into_iter().map(|(p, s, m)| (p, (s, m))).collect() }
    }

    pub fn entries(&self) -> impl Iterator<Item = (&String, &(u64, u128))> {
        self.files.iter()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
}

impl FsDelta {
    pub fn is_empty(&self) -> bool {
        self.created.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }

    pub fn merge(&mut self, other: &FsDelta) {
        for (dst, src) in [(&mut self.created, &other.created), (&mut self.modified, &other.modified), (&mut self.deleted, &other.deleted)] {
            for p in src {
                if !dst.contains(p) {
                    dst.push(p.clone());
                }
            }
        }
    }

    /// "created: a, b; modified: c" with at most `max` names per kind.
    pub fn summary(&self, max: usize) -> String {
        if self.is_empty() {
            return "no files changed".into();
        }
        let part = |label: &str, v: &[String]| {
            if v.is_empty() {
                return None;
            }
            let mut s = v.iter().take(max).cloned().collect::<Vec<_>>().join(", ");
            if v.len() > max {
                s.push_str(&format!(" (+{} more)", v.len() - max));
            }
            Some(format!("{label}: {s}"))
        };
        [part("created", &self.created), part("modified", &self.modified), part("deleted", &self.deleted)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ")
    }
}

const RUNTIMES: &[&str] = &[
    "python3", "python", "pip", "uv", "node", "npm", "pnpm", "yarn", "cargo", "rustc", "go", "gcc", "g++", "clang", "make",
    "cmake", "java", "javac", "mvn", "gradle", "ruby", "php", "dotnet", "git", "docker", "sqlite3", "psql", "redis-cli", "jq", "curl",
];

/// Lower-cased file names in the PATH directories, read once, within a 50 ms budget (earlier PATH
/// entries win, as they do for the shell).
fn path_names() -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    let deadline = std::time::Instant::now() + Duration::from_millis(50); // the probe must stay < 100 ms
    if let Some(path) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&path) {
            if std::time::Instant::now() > deadline {
                break;
            }
            if let Ok(rd) = std::fs::read_dir(&d) {
                names.extend(rd.flatten().map(|e| e.file_name().to_string_lossy().to_ascii_lowercase()));
            }
        }
    }
    names
}

fn on_path(names: &std::collections::HashSet<String>, name: &str) -> bool {
    ["", ".exe", ".cmd", ".bat"].iter().any(|e| names.contains(&format!("{name}{e}")))
}

/// The zero-turn environment fingerprint: injected once before the model's first turn.
pub fn fingerprint(root: &Path, task_timeout: Option<Duration>) -> String {
    let mut lines = vec![format!("cwd: {}", root.display())];
    let mut tree = Vec::new();
    fn rec(dir: &Path, depth: usize, prefix: &str, out: &mut Vec<String>) {
        if depth == 0 || out.len() >= 80 {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            if out.len() >= 80 {
                out.push(format!("{prefix}..."));
                return;
            }
            let name = e.file_name().to_string_lossy().to_string();
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            if is_dir {
                out.push(format!("{prefix}{name}/"));
                if !skip(&name) {
                    rec(&e.path(), depth - 1, &format!("{prefix}  "), out);
                }
            } else {
                out.push(format!("{prefix}{name}"));
            }
        }
    }
    rec(root, 3, "  ", &mut tree);
    lines.push(format!("tree (depth 3):\n{}", if tree.is_empty() { "  (empty)".into() } else { tree.join("\n") }));
    let names = path_names();
    let rt: Vec<&str> = RUNTIMES.iter().copied().filter(|r| on_path(&names, r)).collect();
    lines.push(format!("on PATH: {}", if rt.is_empty() { "(none of the usual runtimes)".into() } else { rt.join(", ") }));
    if let Some(t) = task_timeout {
        lines.push(format!("time limit: {} s for the whole task", t.as_secs()));
    }
    lines.join("\n")
}

fn is_anchor(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    ["error", "traceback", "failed", "failure", "panicked", "fatal", "exception", "assert", "undefined", "not found", "cannot", "denied", "segmentation"]
        .iter()
        .any(|k| l.contains(k))
}

/// Fingerprint of a read's output for dedupe: line-number prefixes (`cat -n`, `grep -n`, `nl`) and
/// trailing spaces removed, so `cat -n f` and `sed -n '1,200p' f` of the same file compare equal.
pub fn output_fingerprint(output: &str) -> String {
    let norm: Vec<&str> = output
        .lines()
        .map(|l| {
            let t = l.trim_start();
            let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
            let rest = &t[digits..];
            if digits > 0 && (rest.starts_with('\t') || rest.starts_with(':') || rest.starts_with("  ")) {
                rest[1..].trim_end()
            } else {
                l.trim_end()
            }
        })
        .filter(|l| !l.is_empty())
        .collect();
    crate::tool::sha256_hex(norm.join("\n").as_bytes())
}

/// Stored observations live in `<dir>/<id>.log`.
pub struct ObsStore {
    dir: PathBuf,
}

impl ObsStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn save(&self, id: &str, text: &str) -> Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)?;
        let p = self.dir.join(format!("{}.log", safe_id(id)));
        std::fs::write(&p, text).with_context(|| format!("writing {}", p.display()))?;
        Ok(p)
    }

    /// Page or grep a stored observation. `start_line` is 1-based; `limit` defaults to 60 (max 400).
    pub fn read(&self, id: &str, grep: Option<&str>, start_line: Option<usize>, limit: Option<usize>) -> Result<String> {
        let p = self.dir.join(format!("{}.log", safe_id(id)));
        let text = std::fs::read_to_string(&p).with_context(|| format!("no stored observation {id:?}"))?;
        let lines: Vec<&str> = text.lines().collect();
        let limit = limit.unwrap_or(60).clamp(1, 400);
        let picked: Vec<(usize, &str)> = match grep.filter(|g| !g.is_empty()) {
            Some(g) => {
                let g = g.to_ascii_lowercase();
                lines.iter().enumerate().filter(|(_, l)| l.to_ascii_lowercase().contains(&g)).map(|(i, l)| (i + 1, *l)).collect()
            }
            None => lines.iter().enumerate().skip(start_line.unwrap_or(1).saturating_sub(1)).map(|(i, l)| (i + 1, *l)).collect(),
        };
        let total = picked.len();
        let mut out: Vec<String> = picked.into_iter().take(limit).map(|(n, l)| format!("{n:>5}: {}", cut(l, 400))).collect();
        if total > limit {
            out.push(format!("[{} more matching lines; raise start_line or limit]", total - limit));
        }
        if out.is_empty() {
            out.push(match grep.filter(|g| !g.is_empty()) {
                Some(g) => format!("(no lines match {g:?})"),
                None => "(no lines in that range)".into(),
            });
        }
        Ok(format!("{} ({} lines total)\n{}", id, lines.len(), out.join("\n")))
    }
}

fn safe_id(id: &str) -> String {
    id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect::<String>() + "…"
    }
}

/// The text the model sees for one command. Short output passes through with a one-line header;
/// longer output (> `max_lines`) is replaced by a digest pointing at `read_obs`.
pub fn digest(id: &str, exit: Option<i32>, dur: Duration, delta: &FsDelta, output: &str, max_lines: usize) -> String {
    let exit_s = exit.map(|c| c.to_string()).unwrap_or_else(|| "killed (timeout)".into());
    let header = format!("[{id} | exit {exit_s} | {:.1}s | {}]", dur.as_secs_f64(), delta.summary(8));
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() <= max_lines {
        return format!("{header}\n{}", output.trim_end());
    }
    let mut anchors: Vec<String> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if is_anchor(l) {
            anchors.push(format!("{:>5}: {}", i + 1, cut(l.trim(), 240)));
            if anchors.len() >= 12 {
                break;
            }
        }
    }
    let head: Vec<String> = lines.iter().take(5).map(|l| cut(l, 240)).collect();
    let tail: Vec<String> = lines.iter().skip(lines.len().saturating_sub(15)).map(|l| cut(l, 240)).collect();
    format!(
        "{header}\n[{} lines of output stored as observation `{id}`; call read_obs(id=\"{id}\", grep=..., start_line=..., limit=...) for more]\n\
         --- error/failure lines ---\n{}\n--- first 5 lines ---\n{}\n--- last 15 lines ---\n{}",
        lines.len(),
        if anchors.is_empty() { "(none found)".into() } else { anchors.join("\n") },
        head.join("\n"),
        tail.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_delta_sees_create_modify_delete_and_skips_caches() {
        let d = std::env::temp_dir().join(format!("soro-obs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("node_modules/x")).unwrap();
        std::fs::write(d.join("src/a.py"), "1").unwrap();
        std::fs::write(d.join("b.txt"), "1").unwrap();
        let before = FsSnapshot::take(&d);
        std::fs::write(d.join("src/a.py"), "22").unwrap();
        std::fs::remove_file(d.join("b.txt")).unwrap();
        std::fs::write(d.join("c.txt"), "new").unwrap();
        std::fs::write(d.join("node_modules/x/ignored.js"), "x").unwrap();
        let delta = before.delta(&FsSnapshot::take(&d));
        assert_eq!(delta.created, vec!["c.txt"]);
        assert_eq!(delta.modified, vec!["src/a.py"]);
        assert_eq!(delta.deleted, vec!["b.txt"]);
        assert!(delta.summary(8).contains("created: c.txt"));
        let fp = fingerprint(&d, Some(Duration::from_secs(900)));
        assert!(fp.contains("src/") && fp.contains("a.py") && fp.contains("900 s"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn digest_keeps_short_output_and_compresses_long_output() {
        let short = digest("c1", Some(0), Duration::from_millis(30), &FsDelta::default(), "ok\n", 40);
        assert!(short.starts_with("[c1 | exit 0") && short.ends_with("ok"));
        let long: String = (0..200).map(|i| if i == 120 { "E   AssertionError: 1 != 2\n".to_string() } else { format!("line {i}\n") }).collect();
        let dg = digest("c2", Some(1), Duration::from_secs(2), &FsDelta::default(), &long, 40);
        assert!(dg.contains("200 lines") && dg.contains("121: E   AssertionError") && dg.contains("line 199"));
        assert!(dg.lines().count() < 40);
    }

    #[test]
    fn fingerprint_ignores_line_number_prefixes() {
        let plain = "alpha\nbeta\n";
        let numbered = "     1\talpha\n     2\tbeta\n";
        let grep_n = "1:alpha\n2:beta\n";
        assert_eq!(output_fingerprint(plain), output_fingerprint(numbered));
        assert_eq!(output_fingerprint(plain), output_fingerprint(grep_n));
        assert_ne!(output_fingerprint(plain), output_fingerprint("alpha\ngamma\n"));
    }

    #[test]
    fn read_obs_pages_and_greps() {
        let d = std::env::temp_dir().join(format!("soro-obs-store-{}", std::process::id()));
        let st = ObsStore::new(&d);
        st.save("c/1", &(1..=100).map(|i| format!("row {i}")).collect::<Vec<_>>().join("\n")).unwrap();
        let page = st.read("c/1", None, Some(50), Some(3)).unwrap();
        assert!(page.contains("50: row 50") && page.contains("52: row 52") && !page.contains("53: row 53"));
        let g = st.read("c/1", Some("row 7"), None, None).unwrap();
        assert!(g.contains("7: row 7") && g.contains("70: row 70"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
