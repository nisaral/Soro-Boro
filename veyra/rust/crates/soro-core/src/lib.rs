//! Soro core: everything that runs without a model.
//!
//! - [`config`]: `soro.toml`
//! - [`tool`]: tool cards and canonical hashing
//! - [`lock`]: `soro.lock` pinning (rug-pull detection)
//! - [`guard`]: loop / no-progress / duplicate-mutation / budget guard
//! - [`wal`]: hash-chained write-ahead log of intents and outcomes
//! - [`trace`]: JSONL event trace

pub mod audit;
pub mod config;
pub mod guard;
pub mod lock;
pub mod tool;
pub mod trace;
pub mod wal;

pub use config::Config;
pub use guard::{Guard, GuardDecision, SideEffect};
pub use lock::{LockCheck, LockFile};
pub use tool::ToolCard;
