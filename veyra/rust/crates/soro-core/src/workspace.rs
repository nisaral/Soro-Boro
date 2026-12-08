//! Where a terminal agent's files live: on this machine, or inside a container (or any machine)
//! reached through an exec prefix such as `docker exec <ctr>`, `podman exec <ctr>` or `ssh host`.
//!
//! The remote backend needs only `sh`, `find` and `tar` inside the container; no bind mount.
//! - snapshots: one `find -printf` (GNU) with a `stat -c` fallback (busybox);
//! - checkpoints: `tar -c` streamed out, stored on the host by content hash; restore removes the
//!   current files (outside skipped dirs) and streams the archive back with `tar -xp` (modes and
//!   mtimes kept);
//! - fingerprint: one probe command (the exec round trip dominates its cost).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::checkpoint::{Checkpoint, CheckpointStore, RestoreReport};
use crate::obs::{FsSnapshot, SKIP_DIRS};
use crate::tool::sha256_hex;

/// Windows looks in System32 before PATH, so a bare `bash`/`sh` would be WSL's launcher rather than
/// the Git/MSYS one on PATH. Resolve bare names through PATH explicitly (System32 last).
pub fn resolve_program(name: &str) -> PathBuf {
    if !cfg!(windows) || name.contains(['/', '\\']) {
        return PathBuf::from(name);
    }
    let Some(path) = std::env::var_os("PATH") else { return PathBuf::from(name) };
    let dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    let sys = |d: &PathBuf| d.to_string_lossy().to_ascii_lowercase().contains("system32");
    for d in dirs.iter().filter(|d| !sys(d)).chain(dirs.iter().filter(|d| sys(d))) {
        for ext in [".exe", ".cmd", ".bat", ""] {
            let p = d.join(format!("{name}{ext}"));
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from(name)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[derive(Debug, Clone)]
pub struct Remote {
    /// e.g. ["docker", "exec", "-i", "task-ctr"]; `sh -c <script>` is appended.
    pub prefix: Vec<String>,
    /// Workspace directory inside the container, e.g. "/app".
    pub root: String,
}

fn prune_expr() -> String {
    let names: Vec<String> = SKIP_DIRS.iter().map(|d| format!("-name {}", sh_quote(d))).collect();
    format!("\\( {} \\) -prune -o", names.join(" -o "))
}

impl Remote {
    /// Run a script inside the container (in the workspace root). Returns (exit code, stdout, stderr).
    pub fn sh(&self, script: &str, stdin: Option<&[u8]>, timeout: Duration) -> Result<(Option<i32>, Vec<u8>, String)> {
        let full = format!("cd {} && {script}", sh_quote(&self.root));
        let mut argv = self.prefix.clone();
        argv.extend(["sh".to_string(), "-c".to_string(), full]);
        let mut c = Command::new(resolve_program(&argv[0]));
        c.args(&argv[1..]).stdout(Stdio::piped()).stderr(Stdio::piped());
        c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
        let mut child = c.spawn().with_context(|| format!("starting {:?}", argv[0]))?;
        if let (Some(data), Some(mut si)) = (stdin, child.stdin.take()) {
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = si.write_all(&data);
            });
        }
        let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (to, ro) = std::sync::mpsc::channel();
        let (te, re) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = so.read_to_end(&mut b);
            let _ = to.send(b);
        });
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = se.read_to_end(&mut b);
            let _ = te.send(b);
        });
        let started = std::time::Instant::now();
        let code = loop {
            match child.try_wait()? {
                Some(st) => break st.code(),
                None if started.elapsed() > timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                None => std::thread::sleep(Duration::from_millis(5)),
            }
        };
        let grace = Duration::from_secs(if code.is_none() { 2 } else { 60 });
        let out = ro.recv_timeout(grace).unwrap_or_default();
        let err = String::from_utf8_lossy(&re.recv_timeout(grace).unwrap_or_default()).to_string();
        Ok((code, out, err))
    }

    fn sh_ok(&self, script: &str, stdin: Option<&[u8]>, timeout: Duration) -> Result<Vec<u8>> {
        let (code, out, err) = self.sh(script, stdin, timeout)?;
        if code != Some(0) {
            bail!("container command failed ({code:?}): {}", err.trim());
        }
        Ok(out)
    }

    pub fn snapshot(&self) -> Result<FsSnapshot> {
        let t = Duration::from_secs(60);
        let gnu = format!("find . {} -type f -printf '%P\\t%s\\t%T@\\n'", prune_expr());
        let out = match self.sh(&gnu, None, t)? {
            (Some(0), out, _) => out,
            // busybox find has no -printf
            _ => self.sh_ok(&format!("find . {} -type f -exec stat -c '%n\t%s\t%Y' {{}} +", prune_expr()), None, t)?,
        };
        let text = String::from_utf8_lossy(&out);
        let entries = text.lines().filter_map(|l| {
            let mut it = l.splitn(3, '\t');
            let (p, sz, mt) = (it.next()?, it.next()?, it.next()?);
            let p = p.strip_prefix("./").unwrap_or(p).to_string();
            let mt: f64 = mt.trim().parse().ok()?;
            Some((p, sz.trim().parse().ok()?, (mt * 1e9) as u128))
        });
        Ok(FsSnapshot::from_entries(entries))
    }

    pub fn read_file(&self, rel: &str) -> Option<String> {
        self.sh_ok(&format!("cat -- {}", sh_quote(rel)), None, Duration::from_secs(30)).ok().map(|b| String::from_utf8_lossy(&b).to_string())
    }

    pub fn fingerprint(&self, task_timeout: Option<Duration>) -> String {
        let runtimes = "python3 python pip uv node npm pnpm yarn cargo rustc go gcc g++ clang make cmake java javac mvn gradle ruby php dotnet git sqlite3 psql redis-cli jq curl";
        let script = format!(
            "echo \"cwd: $(pwd)\"; echo 'tree (depth 3):'; find . -mindepth 1 -maxdepth 3 {} -print 2>/dev/null | sed 's|^\\./|  |' | head -80; \
             printf 'on PATH:'; for r in {runtimes}; do command -v $r >/dev/null 2>&1 && printf ' %s' $r; done; echo; \
             (cat /etc/os-release 2>/dev/null | grep '^PRETTY_NAME=' | cut -d= -f2 | tr -d '\"') | sed 's/^/os: /'",
            prune_expr()
        );
        let mut s = match self.sh(&script, None, Duration::from_secs(20)) {
            Ok((_, out, _)) => String::from_utf8_lossy(&out).trim_end().to_string(),
            Err(e) => format!("(environment probe failed: {e:#})"),
        };
        if let Some(t) = task_timeout {
            s.push_str(&format!("\ntime limit: {} s for the whole task", t.as_secs()));
        }
        s
    }

    fn excludes() -> String {
        SKIP_DIRS.iter().map(|d| format!("--exclude={}", sh_quote(&format!("./{d}")))).chain(
            SKIP_DIRS.iter().map(|d| format!("--exclude={}", sh_quote(&format!("*/{d}")))),
        ).collect::<Vec<_>>().join(" ")
    }

    pub fn tar(&self) -> Result<Vec<u8>> {
        self.sh_ok(&format!("tar {} -cf - .", Self::excludes()), None, Duration::from_secs(300))
    }

    /// Make the workspace exactly the archive (outside skipped directories).
    pub fn replace_with(&self, archive: &[u8]) -> Result<()> {
        let p = prune_expr();
        let script = format!(
            "find . {p} \\( -type f -o -type l \\) -print0 | xargs -0 rm -f -- 2>/dev/null; \
             for i in 1 2 3 4 5 6; do find . -mindepth 1 {p} -type d -empty -print0 | xargs -0 rmdir -- 2>/dev/null; done; \
             tar -xpf -"
        );
        self.sh_ok(&script, Some(archive), Duration::from_secs(300)).map(|_| ())
    }
}

/// The workspace the agent works in.
#[derive(Debug, Clone)]
pub enum Workspace {
    Local(PathBuf),
    Remote(Remote),
}

impl Workspace {
    pub fn snapshot(&self) -> FsSnapshot {
        match self {
            Workspace::Local(p) => FsSnapshot::take(p),
            Workspace::Remote(r) => r.snapshot().unwrap_or_default(),
        }
    }

    pub fn fingerprint(&self, task_timeout: Option<Duration>) -> String {
        match self {
            Workspace::Local(p) => crate::obs::fingerprint(p, task_timeout),
            Workspace::Remote(r) => r.fingerprint(task_timeout),
        }
    }

    pub fn read_file(&self, rel: &str) -> Option<String> {
        match self {
            Workspace::Local(p) => std::fs::read_to_string(p.join(rel)).ok(),
            Workspace::Remote(r) => r.read_file(rel),
        }
    }

    pub fn write_file(&self, rel: &str, content: &str) -> Result<()> {
        match self {
            Workspace::Local(p) => {
                let f = p.join(rel);
                if let Some(d) = f.parent() {
                    std::fs::create_dir_all(d)?;
                }
                std::fs::write(&f, content).with_context(|| format!("writing {}", f.display()))
            }
            Workspace::Remote(r) => r
                .sh_ok(&format!("mkdir -p \"$(dirname -- {q})\" && cat > {q}", q = sh_quote(rel)), Some(content.as_bytes()), Duration::from_secs(60))
                .map(|_| ()),
        }
    }

    pub fn delete_file(&self, rel: &str) -> Result<()> {
        match self {
            Workspace::Local(p) => std::fs::remove_file(p.join(rel)).with_context(|| format!("deleting {rel}")),
            Workspace::Remote(r) => r.sh_ok(&format!("rm -f -- {}", sh_quote(rel)), None, Duration::from_secs(30)).map(|_| ()),
        }
    }

    /// Run an `apply_patch` (Codex patch format) against this workspace. Returns (exit code, output).
    pub fn apply_patch(&self, patch_text: &str) -> (i32, String) {
        let ops = match crate::patch::parse(patch_text) {
            Ok(o) => o,
            Err(e) => return (1, format!("apply_patch: invalid patch: {e:#}")),
        };
        let res = crate::patch::apply(&ops, &mut |p| self.read_file(p), &mut |p, c| self.write_file(p, c), &mut |p| self.delete_file(p));
        match res {
            Ok(summary) => (0, format!("Success. Updated the following files:\n{}", summary.join("\n"))),
            Err(e) => (1, format!("apply_patch: {e:#}\nNo files were changed by the failing hunk; re-read the file and send a patch whose context lines match it exactly.")),
        }
    }

    /// Checkpoint store for this workspace; blobs/archives are kept in `state_dir` on this machine.
    pub fn checkpoints(&self, state_dir: &Path) -> Result<Checkpoints> {
        Ok(match self {
            Workspace::Local(p) => Checkpoints::Local(CheckpointStore::new(p, state_dir)?),
            Workspace::Remote(r) => {
                std::fs::create_dir_all(state_dir.join("archives"))?;
                Checkpoints::Remote { remote: r.clone(), dir: state_dir.to_path_buf(), cps: Vec::new() }
            }
        })
    }
}

/// Checkpoints for either kind of workspace, with one API.
pub enum Checkpoints {
    Local(CheckpointStore),
    Remote { remote: Remote, dir: PathBuf, cps: Vec<Checkpoint> },
}

fn snapshot_manifest(s: &FsSnapshot) -> BTreeMap<String, String> {
    // Whole seconds: tar archives keep mtimes to the second, so a restored file must compare equal.
    s.entries().map(|(p, (sz, mt))| (p.clone(), format!("{sz}:{}", mt / 1_000_000_000))).collect()
}

impl Checkpoints {
    pub fn take(&mut self, label: &str, wal_seq: Option<u64>, msg_index: usize, clean: bool) -> Result<u32> {
        match self {
            Checkpoints::Local(s) => s.take(label, wal_seq, msg_index, clean),
            Checkpoints::Remote { remote, dir, cps } => {
                let files = snapshot_manifest(&remote.snapshot()?);
                let tar = remote.tar()?;
                let h = sha256_hex(&tar);
                let path = dir.join("archives").join(format!("{h}.tar"));
                if !path.exists() {
                    std::fs::write(&path, &tar)?;
                }
                let id = cps.last().map(|c| c.id).unwrap_or(0) + 1;
                let mut cp = Checkpoint { id, label: label.into(), wal_seq, msg_index, clean, files, dirs: Default::default(), modes: Default::default() };
                cp.files.insert("\0archive".into(), h);
                std::fs::write(dir.join(format!("{id}.json")), serde_json::to_vec(&cp)?)?;
                cps.push(cp);
                Ok(id)
            }
        }
    }

    pub fn restore(&mut self, id: u32) -> Result<RestoreReport> {
        match self {
            Checkpoints::Local(s) => s.restore(id),
            Checkpoints::Remote { remote, dir, cps } => {
                let Some(cp) = cps.iter().find(|c| c.id == id) else { bail!("no checkpoint {id}") };
                let h = cp.files.get("\0archive").context("checkpoint has no archive")?;
                let tar = std::fs::read(dir.join("archives").join(format!("{h}.tar")))?;
                let before = remote.snapshot()?;
                remote.replace_with(&tar)?;
                let d = before.delta(&remote.snapshot()?);
                let mut restored = d.created;
                restored.extend(d.modified);
                Ok(RestoreReport { restored, deleted: d.deleted })
            }
        }
    }

    fn list(&self) -> &[Checkpoint] {
        match self {
            Checkpoints::Local(s) => s.all(),
            Checkpoints::Remote { cps, .. } => cps,
        }
    }

    pub fn get(&self, id: u32) -> Option<&Checkpoint> {
        self.list().iter().find(|c| c.id == id)
    }

    pub fn last_clean(&self) -> Option<&Checkpoint> {
        self.list().iter().rev().find(|c| c.clean)
    }

    pub fn differs(&mut self, id: u32) -> Result<bool> {
        match self {
            Checkpoints::Local(s) => s.differs(id),
            Checkpoints::Remote { remote, cps, .. } => {
                let Some(cp) = cps.iter().find(|c| c.id == id) else { bail!("no checkpoint {id}") };
                let mut want = cp.files.clone();
                want.remove("\0archive");
                Ok(snapshot_manifest(&remote.snapshot()?) != want)
            }
        }
    }

    pub fn discard_after(&mut self, id: u32) {
        match self {
            Checkpoints::Local(s) => s.discard_after(id),
            Checkpoints::Remote { cps, .. } => cps.retain(|c| c.id <= id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A "container" that is this machine: `env sh -c ...` with a POSIX root. Exercises the whole
    /// remote code path (find/stat parsing, tar out, wipe + tar in) without Docker.
    fn local_remote(root: &Path) -> Option<Remote> {
        let sh_ok = Command::new(resolve_program("sh")).args(["-c", "command -v tar && command -v find"]).output().ok()?.status.success();
        if !sh_ok {
            return None;
        }
        let posix = if cfg!(windows) {
            let out = Command::new(resolve_program("cygpath")).arg("-u").arg(root).output().ok()?;
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            root.to_string_lossy().to_string()
        };
        Some(Remote { prefix: vec!["env".into()], root: posix })
    }

    #[test]
    fn remote_snapshot_checkpoint_restore_round_trip() {
        let base = std::env::temp_dir().join(format!("soro-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("app");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("keep_empty")).unwrap();
        std::fs::write(root.join("src/main.py"), "print('ok')\n").unwrap();
        std::fs::write(root.join("README.md"), "hello\n").unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref").unwrap();
        let Some(r) = local_remote(&root) else { eprintln!("skipping: no sh/tar"); return };
        let ws = Workspace::Remote(r);

        let snap = ws.snapshot();
        assert_eq!(snap.len(), 2, "two files, .git skipped");
        assert!(ws.fingerprint(None).contains("src"));
        assert_eq!(ws.read_file("README.md").as_deref(), Some("hello\n"));

        let mut cps = ws.checkpoints(&base.join("state")).unwrap();
        let id = cps.take("start", Some(1), 2, true).unwrap();
        assert!(!cps.differs(id).unwrap());

        std::fs::write(root.join("src/main.py"), "broken(").unwrap();
        std::fs::remove_file(root.join("README.md")).unwrap();
        std::fs::create_dir_all(root.join("build_junk/deep")).unwrap();
        std::fs::write(root.join("build_junk/deep/x.o"), "x").unwrap();
        std::fs::write(root.join(".git/HEAD"), "changed").unwrap();
        let d = snap.delta(&ws.snapshot());
        assert_eq!(d.created, vec!["build_junk/deep/x.o"]);
        assert_eq!(d.deleted, vec!["README.md"]);
        assert!(cps.differs(id).unwrap());

        let rep = cps.restore(id).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("src/main.py")).unwrap(), "print('ok')\n");
        assert!(root.join("README.md").exists() && !root.join("build_junk").exists() && root.join("keep_empty").is_dir());
        assert_eq!(std::fs::read_to_string(root.join(".git/HEAD")).unwrap(), "changed", "skipped dirs untouched");
        assert!(rep.deleted.contains(&"build_junk/deep/x.o".to_string()));
        assert!(!cps.differs(id).unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }
}
