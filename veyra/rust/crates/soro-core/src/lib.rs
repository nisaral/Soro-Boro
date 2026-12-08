//! Soro core: everything that runs without a model.
//!
//! - [`config`]: `soro.toml`
//! - [`tool`]: tool cards and canonical hashing
//! - [`lock`]: `soro.lock` pinning (rug-pull detection)
//! - [`guard`]: loop / no-progress / duplicate-mutation / budget guard
//! - [`wal`]: hash-chained write-ahead log of intents and outcomes
//! - [`trace`]: JSONL event trace

pub mod audit;
pub mod checkpoint;
pub mod config;
pub mod contract;
pub mod guard;
pub mod hook;
pub mod lock;
pub mod obs;
pub mod patch;
pub mod phase;
pub mod policy;
pub mod tool;
pub mod trace;
pub mod wal;
pub mod workspace;

pub use config::Config;
pub use guard::{Guard, GuardDecision, NoProgress, SideEffect};
pub use hook::{evaluate_hook, ActionEvent, HookConfig, HookDecision, HookDecisionKind, HookStage};
pub use policy::{PolicyActionKind, PolicyConfig, PolicyDecision, PolicyRule, PolicyTestReport};
pub use lock::{LockCheck, LockFile};
pub use tool::ToolCard;
