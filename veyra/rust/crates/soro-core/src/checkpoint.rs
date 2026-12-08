//! WAL-linked workspace checkpoints with rollback.
//!
//! A checkpoint is a manifest (relative path -> sha256) plus content-addressed blobs under
//! `<state dir>/blobs/`, so unchanged files cost nothing after the first checkpoint. Each checkpoint
//! records the WAL sequence number it was taken at and the message index of the turn that led to it,
//! so a rollback can restore the files *and* prune the failed branch of the conversation.
//! Restoring writes back every file whose content differs and deletes files that did not exist.
//! Directories in [`crate::obs::SKIP_DIRS`] are neither saved nor touched.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::obs::walk;
use crate::tool::sha256_hex;

/// Files larger than this are recorded but not stored (and so not restored).
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    pub id: u32,
    pub label: String,
    pub wal_seq: Option<u64>,
    /// Conversation length when the checkpoint was taken (messages before this index are kept on rollback).
    pub msg_index: usize,
    /// True when the workspace was in a known-good state (e.g. the last command succeeded).
    pub clean: bool,
    pub files: BTreeMap<String, String>,
    /// Directories that existed (so restore keeps them even when empty).
    #[serde(default)]
    pub dirs: BTreeSet<String>,
    /// Unix permission bits per file (executable scripts must stay executable after a restore).
    #[serde(default)]
    pub modes: BTreeMap<String, u32>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreReport {
    pub restored: Vec<String>,
    pub deleted: Vec<String>,
}

pub struct CheckpointStore {
    root: PathBuf,
    dir: PathBuf,
    checkpoints: Vec<Checkpoint>,
    /// path -> (size, mtime ns, hash): skip re-hashing unchanged files.
    cache: HashMap<String, (u64, u128, String)>,
}

impl CheckpointStore {
    /// `root` is the workspace; `dir` is where blobs and manifests go (keep it outside `root` or in a
    /// skipped directory such as `.soro/`).
    pub fn new(root: impl Into<PathBuf>, dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(dir.join("blobs"))?;
        Ok(Self { root: root.into(), dir, checkpoints: Vec::new(), cache: HashMap::new() })
    }

    fn manifest(&mut self) -> Result<(BTreeMap<String, String>, BTreeMap<String, u32>)> {
        let mut files = BTreeMap::new();
        #[allow(unused_mut)] // only filled on unix
        let mut modes = BTreeMap::new();
        for (rel, meta) in walk(&self.root) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                modes.insert(rel.clone(), meta.permissions().mode());
            }
            let mt = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
            if meta.len() > MAX_FILE_BYTES {
                files.insert(rel, format!("big:{}:{mt}", meta.len()));
                continue;
            }
            let hash = match self.cache.get(&rel) {
                Some((sz, m, h)) if *sz == meta.len() && *m == mt => h.clone(),
                _ => {
                    let Ok(bytes) = std::fs::read(self.root.join(&rel)) else { continue };
                    let h = sha256_hex(&bytes);
                    let blob = self.dir.join("blobs").join(&h);
                    if !blob.exists() {
                        std::fs::write(&blob, &bytes).with_context(|| format!("saving blob for {rel}"))?;
                    }
                    self.cache.insert(rel.clone(), (meta.len(), mt, h.clone()));
                    h
                }
            };
            files.insert(rel, hash);
        }
        Ok((files, modes))
    }

    pub fn take(&mut self, label: &str, wal_seq: Option<u64>, msg_index: usize, clean: bool) -> Result<u32> {
        let (files, modes) = self.manifest()?;
        let dirs = walk_dirs(&self.root);
        let id = self.checkpoints.last().map(|c| c.id).unwrap_or(0) + 1;
        let cp = Checkpoint { id, label: label.to_string(), wal_seq, msg_index, clean, files, dirs, modes };
        std::fs::write(self.dir.join(format!("{id}.json")), serde_json::to_vec(&cp)?)?;
        self.checkpoints.push(cp);
        Ok(id)
    }

    pub fn get(&self, id: u32) -> Option<&Checkpoint> {
        self.checkpoints.iter().find(|c| c.id == id)
    }

    pub fn all(&self) -> &[Checkpoint] {
        &self.checkpoints
    }

    pub fn last(&self) -> Option<&Checkpoint> {
        self.checkpoints.last()
    }

    pub fn last_clean(&self) -> Option<&Checkpoint> {
        self.checkpoints.iter().rev().find(|c| c.clean)
    }

    /// True if the workspace's files differ from checkpoint `id` (a rollback would change something).
    pub fn differs(&mut self, id: u32) -> Result<bool> {
        let Some(files) = self.get(id).map(|c| c.files.clone()) else { bail!("no checkpoint {id}") };
        Ok(self.manifest()?.0 != files)
    }

    /// Forget checkpoints taken after `id` (their branch of the conversation was pruned).
    pub fn discard_after(&mut self, id: u32) {
        self.checkpoints.retain(|c| c.id <= id);
    }

    pub fn len(&self) -> usize {
        self.checkpoints.len()
    }

    pub fn is_empty(&self) -> bool {
        self.checkpoints.is_empty()
    }

    /// Put the workspace back exactly as it was at checkpoint `id` (except big and skipped files).
    pub fn restore(&mut self, id: u32) -> Result<RestoreReport> {
        let Some(cp) = self.get(id).cloned() else { bail!("no checkpoint {id}") };
        let mut rep = RestoreReport::default();
        for (rel, _) in walk(&self.root) {
            if !cp.files.contains_key(&rel) {
                std::fs::remove_file(self.root.join(&rel)).with_context(|| format!("removing {rel}"))?;
                self.cache.remove(&rel);
                rep.deleted.push(rel);
            }
        }
        for (rel, hash) in &cp.files {
            if hash.starts_with("big:") {
                continue;
            }
            let p = self.root.join(rel);
            let same = std::fs::read(&p).map(|b| &sha256_hex(&b) == hash).unwrap_or(false);
            if !same {
                let bytes = std::fs::read(self.dir.join("blobs").join(hash)).with_context(|| format!("missing blob for {rel}"))?;
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&p, bytes).with_context(|| format!("restoring {rel}"))?;
                self.cache.remove(rel);
                rep.restored.push(rel.clone());
            }
            #[cfg(unix)]
            if let Some(mode) = cp.modes.get(rel) {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(*mode));
            }
        }
        for d in &cp.dirs {
            let _ = std::fs::create_dir_all(self.root.join(d));
        }
        remove_empty_dirs(&self.root, &self.root, &cp.dirs);
        Ok(rep)
    }
}

/// Every directory under `root` (relative), skipping the same directories as `walk`.
fn walk_dirs(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) && !crate::obs::SKIP_DIRS.contains(&name.as_str()) {
                if let Ok(rel) = e.path().strip_prefix(root) {
                    out.insert(rel.to_string_lossy().replace('\\', "/"));
                }
                stack.push(e.path());
            }
        }
    }
    out
}

/// Remove directories that are empty and did not exist at the checkpoint. Returns true if `dir` is empty.
fn remove_empty_dirs(root: &Path, dir: &Path, keep: &BTreeSet<String>) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    let mut empty = true;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if e.file_type().map(|t| t.is_dir()).unwrap_or(false) && !crate::obs::SKIP_DIRS.contains(&name.as_str()) {
            let rel = e.path().strip_prefix(root).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default();
            if remove_empty_dirs(root, &e.path(), keep) && !keep.contains(&rel) {
                let _ = std::fs::remove_dir(e.path());
            } else {
                empty = false;
            }
        } else {
            empty = false;
        }
    }
    empty
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_undoes_edits_creations_and_deletions() {
        let base = std::env::temp_dir().join(format!("soro-ckpt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join("src/main.c"), "int main(){return 0;}").unwrap();
        std::fs::write(ws.join("Makefile"), "all:\n\tcc src/main.c").unwrap();
        std::fs::write(ws.join(".git/HEAD"), "ref").unwrap();
        let mut st = CheckpointStore::new(&ws, base.join("state")).unwrap();
        let id = st.take("before edit", Some(7), 3, true).unwrap();
        assert_eq!(st.get(id).unwrap().wal_seq, Some(7));

        std::fs::write(ws.join("src/main.c"), "garbage").unwrap();
        std::fs::remove_file(ws.join("Makefile")).unwrap();
        std::fs::create_dir_all(ws.join("tmp/deep")).unwrap();
        std::fs::write(ws.join("tmp/deep/junk.o"), "x").unwrap();
        std::fs::write(ws.join(".git/HEAD"), "changed").unwrap();
        st.take("broken", None, 9, false).unwrap();
        assert_eq!(st.last_clean().unwrap().id, id);

        let rep = st.restore(id).unwrap();
        assert_eq!(std::fs::read_to_string(ws.join("src/main.c")).unwrap(), "int main(){return 0;}");
        assert!(ws.join("Makefile").exists() && !ws.join("tmp").exists());
        assert_eq!(std::fs::read_to_string(ws.join(".git/HEAD")).unwrap(), "changed", "skipped dirs are untouched");
        assert!(rep.deleted.contains(&"tmp/deep/junk.o".to_string()));
        assert!(!st.differs(id).unwrap(), "after restore the workspace matches the checkpoint");
        assert_eq!(rep.restored.len(), 2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keeps_preexisting_empty_dirs_and_discards_later_checkpoints() {
        let base = std::env::temp_dir().join(format!("soro-ckpt2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("empty_keep")).unwrap();
        std::fs::write(ws.join("a.txt"), "a").unwrap();
        let mut st = CheckpointStore::new(&ws, base.join("state")).unwrap();
        let first = st.take("start", None, 2, true).unwrap();
        std::fs::create_dir_all(ws.join("new_empty")).unwrap();
        std::fs::remove_dir(ws.join("empty_keep")).unwrap();
        std::fs::write(ws.join("a.txt"), "b").unwrap();
        assert!(st.differs(first).unwrap());
        let later = st.take("later", None, 9, true).unwrap();
        st.restore(first).unwrap();
        assert!(ws.join("empty_keep").is_dir(), "pre-existing empty dir restored");
        assert!(!ws.join("new_empty").exists(), "new empty dir removed");
        st.discard_after(first);
        assert!(st.get(later).is_none() && st.last_clean().unwrap().id == first);
        assert_eq!(st.take("next", None, 3, true).unwrap(), first + 1);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn restore_keeps_executable_bit() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("soro-ckpt3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("run.sh"), "#!/bin/sh").unwrap();
        std::fs::set_permissions(ws.join("run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut st = CheckpointStore::new(&ws, base.join("state")).unwrap();
        let id = st.take("s", None, 2, true).unwrap();
        std::fs::remove_file(ws.join("run.sh")).unwrap();
        st.restore(id).unwrap();
        assert_eq!(std::fs::metadata(ws.join("run.sh")).unwrap().permissions().mode() & 0o777, 0o755);
        let _ = std::fs::remove_dir_all(&base);
    }
}
