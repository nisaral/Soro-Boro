//! JSONL event trace: one line per decision (call allowed, blocked, lock mismatch, upstream error).
//! OpenTelemetry export comes later; JSONL is enough to debug and to build SoroBench traces from.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use serde_json::Value;

use crate::wal::now_ms;

pub struct Trace {
    file: Option<Mutex<File>>,
}

impl Trace {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)?;
            }
        }
        let f = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self { file: Some(Mutex::new(f)) })
    }

    pub fn disabled() -> Self {
        Self { file: None }
    }

    pub fn event(&self, kind: &str, mut fields: Value) {
        let Some(f) = &self.file else { return };
        if let Value::Object(m) = &mut fields {
            m.insert("ts_ms".into(), now_ms().into());
            m.insert("event".into(), kind.into());
        }
        if let Ok(mut f) = f.lock() {
            let _ = writeln!(f, "{fields}");
        }
    }
}
