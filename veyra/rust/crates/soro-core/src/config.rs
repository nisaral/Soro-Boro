//! `soro.toml` configuration.
//!
//! ```toml
//! [[server]]
//! name = "fs"
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]
//! trust = "trusted"          # or "untrusted" (default)
//!
//! [guard]
//! window_sec = 120           # duplicate-mutation window
//! max_identical_reads = 5    # identical read calls allowed inside the window before "no progress" block
//! max_calls = 500            # per-session call budget
//!
//! [proxy]
//! mode = "static"           # static (all tools, fixed per session) | find (soro_find_tools + soro_call)
//!
//! [router]                 # used by `soro route` and by mode = "find"
//! engine = "embed"           # embed | llm | soro-http
//! k = 16
//! # engine = "llm": base_url = "http://localhost:11434/v1", model = "qwen3:8b", api_key_env = "OPENAI_API_KEY"
//! # engine = "soro-http": url = "http://127.0.0.1:8765"   (Soro-Kev via `soro-boro serve`)
//! [router.gate]
//! exec_p = 0.95              # auto-execute only read-only tools at or above this confidence
//! auto_execute = []          # mutating tools you allow to run without asking
//!
//! [lock]
//! path = "soro.lock"
//! on_change = "block"        # block | warn
//! on_new = "warn"            # block | warn
//!
//! [trace]
//! path = ".soro/trace.jsonl"
//! wal = ".soro/wal.jsonl"
//! wal_results = "hash"       # hash | full | none; arguments are never written
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Trust {
    Trusted,
    #[default]
    Untrusted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Optional gitignored dotenv file (e.g. `.soro/env/<server>.env`) loaded before `env`.
    #[serde(default)]
    pub env_file: Option<PathBuf>,
    #[serde(default)]
    pub trust: Trust,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuardConfig {
    #[serde(default = "d_window")]
    pub window_sec: u64,
    #[serde(default = "d_reads")]
    pub max_identical_reads: u32,
    #[serde(default = "d_calls")]
    pub max_calls: u32,
}
fn d_window() -> u64 {
    120
}
fn d_reads() -> u32 {
    5
}
fn d_calls() -> u32 {
    500
}
impl Default for GuardConfig {
    fn default() -> Self {
        Self { window_sec: d_window(), max_identical_reads: d_reads(), max_calls: d_calls() }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OnMismatch {
    Block,
    Warn,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockConfig {
    #[serde(default = "d_lock")]
    pub path: PathBuf,
    #[serde(default = "d_block")]
    pub on_change: OnMismatch,
    #[serde(default = "d_warn")]
    pub on_new: OnMismatch,
}
fn d_lock() -> PathBuf {
    PathBuf::from("soro.lock")
}
fn d_block() -> OnMismatch {
    OnMismatch::Block
}
fn d_warn() -> OnMismatch {
    OnMismatch::Warn
}
impl Default for LockConfig {
    fn default() -> Self {
        Self { path: d_lock(), on_change: d_block(), on_new: d_warn() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceConfig {
    #[serde(default = "d_trace")]
    pub path: PathBuf,
    #[serde(default = "d_wal")]
    pub wal: PathBuf,
    /// hash (default) | full | none. See [`crate::wal::ResultPolicy`].
    #[serde(default)]
    pub wal_results: crate::wal::ResultPolicy,
}
fn d_trace() -> PathBuf {
    PathBuf::from(".soro/trace.jsonl")
}
fn d_wal() -> PathBuf {
    PathBuf::from(".soro/wal.jsonl")
}
impl Default for TraceConfig {
    fn default() -> Self {
        Self { path: d_trace(), wal: d_wal(), wal_results: Default::default() }
    }
}

/// How tools are presented to the agent.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum ProxyMode {
    /// Mode A: every tool, fixed for the session (default).
    #[default]
    Static,
    /// Mode B: two fixed tools, `soro_find_tools` and `soro_call`, for catalogs too large to list.
    Find,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProxyConfig {
    #[serde(default)]
    pub mode: ProxyMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub proxy: ProxyConfig,
    /// `[router]` table, parsed by soro-route (kept raw so core does not depend on routing).
    #[serde(default)]
    pub router: Option<serde_json::Value>,
    /// `[run]` table for the `soro run` agent harness, parsed by soro-run.
    #[serde(default)]
    pub run: Option<serde_json::Value>,
    #[serde(default, rename = "server")]
    pub servers: Vec<ServerConfig>,
    #[serde(default)]
    pub guard: GuardConfig,
    #[serde(default)]
    pub lock: LockConfig,
    #[serde(default)]
    pub trace: TraceConfig,
    #[serde(default)]
    pub hook: crate::hook::HookConfig,
    #[serde(default)]
    pub policy: crate::policy::PolicyConfig,
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(text).context("invalid soro.toml")?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut cfg = Self::parse(&text)?;
        // Relative paths in the config are relative to the config file.
        if let Some(dir) = path.parent() {
            if let Some(serde_json::Value::Object(r)) = cfg.router.as_mut() {
                for key in ["embed_cache", "model_dir"] {
                    if let Some(serde_json::Value::String(p)) = r.get_mut(key) {
                        if std::path::Path::new(p.as_str()).is_relative() {
                            *p = dir.join(&*p).to_string_lossy().into_owned();
                        }
                    }
                }
                r.entry("embed_cache").or_insert_with(|| dir.join(".soro/embeddings.json").to_string_lossy().into_owned().into());
            } else if cfg.router.is_none() {
                cfg.router = Some(serde_json::json!({"embed_cache": dir.join(".soro/embeddings.json").to_string_lossy()}));
            }
            for p in [&mut cfg.lock.path, &mut cfg.trace.path, &mut cfg.trace.wal, &mut cfg.hook.state_path] {
                if p.is_relative() {
                    *p = dir.join(&*p);
                }
            }
            for s in &mut cfg.servers {
                if let Some(ef) = s.env_file.as_mut() {
                    if ef.is_relative() {
                        *ef = dir.join(&*ef);
                    }
                }
            }
        }
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for s in &self.servers {
            if s.name.is_empty() || s.name.contains("__") {
                bail!("server name {:?} must be non-empty and must not contain '__'", s.name);
            }
            if !seen.insert(&s.name) {
                bail!("duplicate server name {:?}", s.name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_with_defaults() {
        let cfg = Config::parse(
            r#"
[[server]]
name = "fs"
command = "npx"
args = ["-y", "server"]
trust = "trusted"

[[server]]
name = "web"
command = "uvx"
"#,
        )
        .unwrap();
        assert_eq!(cfg.servers.len(), 2);
        assert_eq!(cfg.servers[0].trust, Trust::Trusted);
        assert_eq!(cfg.servers[1].trust, Trust::Untrusted);
        assert_eq!(cfg.guard.window_sec, 120);
        assert_eq!(cfg.lock.on_change, OnMismatch::Block);
    }

    #[test]
    fn rejects_duplicate_and_bad_names() {
        assert!(Config::parse("[[server]]\nname='a'\ncommand='x'\n[[server]]\nname='a'\ncommand='y'").is_err());
        assert!(Config::parse("[[server]]\nname='a__b'\ncommand='x'").is_err());
    }
}
