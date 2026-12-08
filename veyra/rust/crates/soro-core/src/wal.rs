//! Hash-chained write-ahead log (JSONL), ported from `soro_boro/wal.py`.
//!
//! Every mutating call writes an `intent` record before it runs and an `outcome` record after.
//! Each record carries the hash of the previous one, so edits to the log are detectable
//! (`soro wal verify`). On restart the proxy replays recent successful outcomes into the guard,
//! so a duplicate mutation is still blocked across a crash or restart.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tool::sha256_hex;

pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WalRecord {
    pub seq: u64,
    pub ts_ms: u64,
    pub kind: String, // "intent" | "outcome"
    pub key: String,
    pub server: String,
    pub tool: String,
    #[serde(default)]
    pub status: Option<String>, // outcome: "success" | "error"
    #[serde(default)]
    pub result: Option<Value>,
    pub prev_hash: String,
    pub hash: String,
}

impl WalRecord {
    fn compute_hash(&self) -> String {
        let body = serde_json::json!({
            "seq": self.seq, "ts_ms": self.ts_ms, "kind": self.kind, "key": self.key,
            "server": self.server, "tool": self.tool, "status": self.status, "result": self.result,
        });
        sha256_hex(format!("{}{}", self.prev_hash, body).as_bytes())
    }
}

pub struct Wal {
    path: PathBuf,
    file: File,
}

/// Cross-process advisory lock on `<path>.lock`; released when dropped.
///
/// Several processes may write one WAL (the proxy, every `soro hook` invocation that a harness
/// runs in parallel, `soro run`). A sidecar lock file is used rather than locking the WAL itself,
/// because Windows locks are mandatory and would stop readers that use a second handle.
pub struct FileLock(#[allow(dead_code)] File);

impl FileLock {
    pub fn exclusive(path: &Path) -> Result<Self> {
        let f = Self::open(path)?;
        f.lock().with_context(|| format!("locking {}", path.display()))?;
        Ok(Self(f))
    }

    pub fn shared(path: &Path) -> Result<Self> {
        let f = Self::open(path)?;
        f.lock_shared().with_context(|| format!("locking {}", path.display()))?;
        Ok(Self(f))
    }

    fn open(path: &Path) -> Result<File> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))
    }
}

pub fn lock_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".lock");
    PathBuf::from(s)
}

/// Last record of the WAL, read from the end of the file (callers hold the lock).
fn read_tail(path: &Path) -> Result<Option<WalRecord>> {
    let Ok(mut f) = File::open(path) else { return Ok(None) };
    let len = f.metadata()?.len();
    const CHUNK: u64 = 64 * 1024;
    let start = len.saturating_sub(CHUNK);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = String::new();
    f.read_to_string(&mut buf)?;
    let mut lines = buf.lines().filter(|l| !l.trim().is_empty());
    let last = lines.next_back();
    // A chunk that starts mid-file and holds only one (possibly partial) line: fall back to a full read.
    if start > 0 && lines.next().is_none() {
        return Ok(read_unlocked(path)?.pop());
    }
    match last {
        Some(l) => Ok(Some(serde_json::from_str(l).with_context(|| format!("{}: bad last record", path.display()))?)),
        None => Ok(None),
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// UTC RFC 3339 timestamp (second precision) for a Unix time in milliseconds.
pub fn iso8601(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// How much of a tool result the WAL keeps on disk.
/// Arguments are never written: records carry only the hashed call key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ResultPolicy {
    /// Only a SHA-256 and the byte length (default): proves what came back without storing it.
    #[default]
    Hash,
    /// The full result (lets a restarted proxy hand the agent the original result).
    Full,
    /// Nothing.
    None,
}

impl ResultPolicy {
    pub fn apply(self, result: &Value) -> Option<Value> {
        match self {
            ResultPolicy::Full => Some(result.clone()),
            ResultPolicy::None => None,
            ResultPolicy::Hash => {
                let text = result.to_string();
                Some(serde_json::json!({"soro_redacted": true, "sha256": sha256_hex(text.as_bytes()), "bytes": text.len()}))
            }
        }
    }
}

impl Wal {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let file = OpenOptions::new().create(true).append(true).open(path).with_context(|| format!("opening {}", path.display()))?;
        Ok(Self { path: path.to_path_buf(), file })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record. The chain tail is re-read under an exclusive lock, so concurrent writers
    /// from different processes extend one chain instead of forking it.
    pub fn append(&mut self, kind: &str, key: &str, server: &str, tool: &str, status: Option<&str>, result: Option<Value>) -> Result<WalRecord> {
        let _lock = FileLock::exclusive(&lock_path(&self.path))?;
        let (prev_hash, seq) = match read_tail(&self.path)? {
            Some(r) => (r.hash, r.seq + 1),
            None => (GENESIS.to_string(), 0),
        };
        let mut rec = WalRecord {
            seq,
            ts_ms: now_ms(),
            kind: kind.into(),
            key: key.into(),
            server: server.into(),
            tool: tool.into(),
            status: status.map(Into::into),
            result,
            prev_hash,
            hash: String::new(),
        };
        rec.hash = rec.compute_hash();
        let mut line = serde_json::to_string(&rec)?;
        line.push('\n');
        self.file.write_all(line.as_bytes())?; // one write per record: no interleaved lines
        self.file.flush()?;
        self.file.sync_data().ok();
        Ok(rec)
    }
}

/// All records, read under a shared lock so a concurrent append is never seen half-written.
pub fn read_all(path: &Path) -> Result<Vec<WalRecord>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let _lock = FileLock::shared(&lock_path(path))?;
    read_unlocked(path)
}

fn read_unlocked(path: &Path) -> Result<Vec<WalRecord>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (i, line) in BufReader::new(File::open(path)?).lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        out.push(serde_json::from_str(&line).with_context(|| format!("{}: bad record on line {}", path.display(), i + 1))?);
    }
    Ok(out)
}

/// Check the hash chain. Returns the number of records.
pub fn verify(path: &Path) -> Result<usize> {
    let recs = read_all(path)?;
    let mut prev = GENESIS.to_string();
    for r in &recs {
        if r.prev_hash != prev {
            bail!("WAL chain broken at seq {}: prev_hash does not match previous record", r.seq);
        }
        if r.compute_hash() != r.hash {
            bail!("WAL record seq {} was modified (hash mismatch)", r.seq);
        }
        prev = r.hash.clone();
    }
    Ok(recs.len())
}

/// Intents with no matching outcome: calls that may or may not have happened (crash mid-call).
pub fn orphaned_intents(recs: &[WalRecord]) -> Vec<&WalRecord> {
    recs.iter()
        .filter(|r| r.kind == "intent")
        .filter(|i| !recs.iter().any(|o| o.kind == "outcome" && o.key == i.key && o.seq > i.seq))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("soro-wal-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn iso_and_redaction() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_733_400_000_000), "2024-12-05T12:00:00Z");
        let r = serde_json::json!({"card_token": "tok_live_secret"});
        let red = ResultPolicy::Hash.apply(&r).unwrap();
        assert!(!red.to_string().contains("tok_live_secret"));
        assert_eq!(ResultPolicy::None.apply(&r), None);
    }

    #[test]
    fn chain_verifies_and_detects_tampering() {
        let p = tmp("chain");
        {
            let mut w = Wal::open(&p).unwrap();
            w.append("intent", "k1", "pay", "refund", None, None).unwrap();
            w.append("outcome", "k1", "pay", "refund", Some("success"), Some(serde_json::json!({"ok":true}))).unwrap();
        }
        // reopen continues the chain
        {
            let mut w = Wal::open(&p).unwrap();
            w.append("intent", "k2", "pay", "refund", None, None).unwrap();
        }
        assert_eq!(verify(&p).unwrap(), 3);
        let recs = read_all(&p).unwrap();
        assert_eq!(orphaned_intents(&recs).len(), 1);

        let text = std::fs::read_to_string(&p).unwrap().replace("\"ok\":true", "\"ok\":false");
        std::fs::write(&p, text).unwrap();
        assert!(verify(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn concurrent_writers_extend_one_chain() {
        let p = tmp("concurrent");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        // A fresh handle per append, like separate hook processes.
                        let mut w = Wal::open(&p).unwrap();
                        w.append("intent", &format!("k{t}-{i}"), "s", "t", None, None).unwrap();
                    }
                })
            })
            .collect();
        for h in threads {
            h.join().unwrap();
        }
        assert_eq!(verify(&p).unwrap(), 200);
    }
}
