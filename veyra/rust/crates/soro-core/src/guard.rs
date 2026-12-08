//! Session guard: duplicate mutations, no-progress read loops, and a call budget.
//!
//! Ported in spirit from `soro_boro` (`@soro_wrap` loop guard). The key for "the same call" is the
//! tool plus its canonicalised arguments, so `{"a":1,"b":2}` and `{"b":2,"a":1}` are the same call.
//!
//! Side-effect class comes from MCP annotations today (`readOnlyHint`, `destructiveHint`).
//! A server that declares nothing is treated as `Unknown`, which the guard handles like a mutation:
//! about 40% of public servers omit `readOnlyHint`, and guessing "read" for them is how double
//! charges happen. Week 4+ adds the Soro-Kev `is_mutation` head to classify these.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::config::GuardConfig;
use crate::tool::{canonical, sha256_hex, ToolCard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    Read,
    Mutation,
    Unknown,
}

impl SideEffect {
    pub fn of(tool: &ToolCard) -> Self {
        match (tool.read_only_hint(), tool.destructive_hint()) {
            (Some(true), _) => SideEffect::Read,
            (Some(false), _) | (_, Some(true)) => SideEffect::Mutation,
            _ => SideEffect::Unknown,
        }
    }
    fn mutating(self) -> bool {
        !matches!(self, SideEffect::Read)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum GuardDecision {
    Allow,
    /// Same mutation already succeeded inside the window: do not run it again. Carries the earlier result.
    PreventDuplicate { previous: Value, seconds_ago: u64, at_ms: u64 },
    /// Same mutation is still running (concurrent retry): do not start a second copy.
    InFlight,
    /// Identical read repeated too often with nothing changing in between.
    NoProgress { repeats: u32 },
    /// Session call budget used up.
    BudgetExceeded { max_calls: u32 },
}

impl GuardDecision {
    /// Message returned to the agent as a tool error, written so an LLM can act on it.
    pub fn agent_message(&self, tool: &str) -> Option<String> {
        match self {
            GuardDecision::Allow => None,
            GuardDecision::PreventDuplicate { seconds_ago, at_ms, .. } => Some(format!(
                "[soro-guard: duplicate mutation blocked; returning cached result from {} ({seconds_ago}s ago)]\n\
                 `{tool}` was NOT run again: an identical call already succeeded. The result below is the earlier \
                 one, not a fresh execution, so nothing has changed since then. Do not retry with tweaked \
                 arguments to force a re-run; if a second, separate operation is really intended, ask the user.",
                crate::wal::iso8601(*at_ms)
            )),
            GuardDecision::InFlight => Some(format!(
                "soro: `{tool}` with identical arguments is already running; not starting a second copy. Wait for \
                 the first call's result."
            )),
            GuardDecision::NoProgress { repeats } => Some(format!(
                "soro: `{tool}` was called {repeats} times with identical arguments and nothing else changed. \
                 Repeating it will return the same thing. Try a different tool or arguments, or ask the user."
            )),
            GuardDecision::BudgetExceeded { max_calls } => Some(format!(
                "soro: this session hit its tool-call budget ({max_calls} calls). Stop and report progress to the user."
            )),
        }
    }
}

#[derive(Debug)]
struct Done {
    at: Instant,
    at_ms: u64,
    result: Value,
}

/// Per-session guard state. One proxy process = one session.
#[derive(Debug)]
pub struct Guard {
    cfg: GuardConfig,
    calls: u32,
    /// key -> successful mutation result
    done: HashMap<String, Done>,
    in_flight: HashMap<String, Instant>,
    /// recent call keys, newest last, for read no-progress detection
    recent: VecDeque<(Instant, String)>,
}

impl Guard {
    pub fn new(cfg: GuardConfig) -> Self {
        Self { cfg, calls: 0, done: HashMap::new(), in_flight: HashMap::new(), recent: VecDeque::new() }
    }

    pub fn call_key(server: &str, tool: &str, args: &Value) -> String {
        sha256_hex(format!("{server}\u{0}{tool}\u{0}{}", canonical(args)).as_bytes())
    }

    fn window(&self) -> Duration {
        Duration::from_secs(self.cfg.window_sec)
    }

    /// Decide before running a call. If `Allow` is returned for a mutating call, the caller must later
    /// call [`Guard::finish`] with the same key.
    pub fn check(&mut self, key: &str, effect: SideEffect, now: Instant) -> GuardDecision {
        let window = self.window();
        self.done.retain(|_, d| now.duration_since(d.at) <= window);
        while self.recent.front().is_some_and(|(t, _)| now.duration_since(*t) > window) {
            self.recent.pop_front();
        }

        if self.calls >= self.cfg.max_calls {
            return GuardDecision::BudgetExceeded { max_calls: self.cfg.max_calls };
        }

        if effect.mutating() {
            if let Some(d) = self.done.get(key) {
                return GuardDecision::PreventDuplicate {
                    previous: d.result.clone(),
                    seconds_ago: now.duration_since(d.at).as_secs(),
                    at_ms: d.at_ms,
                };
            }
            if self.in_flight.contains_key(key) {
                return GuardDecision::InFlight;
            }
            self.in_flight.insert(key.to_string(), now);
        } else {
            // Count trailing identical calls: only repeats with nothing else in between are "no progress".
            let trailing = self.recent.iter().rev().take_while(|(_, k)| k == key).count() as u32;
            if trailing >= self.cfg.max_identical_reads {
                return GuardDecision::NoProgress { repeats: trailing + 1 };
            }
        }

        self.calls += 1;
        self.recent.push_back((now, key.to_string()));
        GuardDecision::Allow
    }

    /// Record the outcome of an allowed call. Only successful mutations are remembered as done,
    /// so a failed write can be retried.
    pub fn finish(&mut self, key: &str, effect: SideEffect, success: bool, result: &Value, now: Instant) {
        if effect.mutating() {
            self.in_flight.remove(key);
            if success {
                self.done.insert(key.to_string(), Done { at: now, at_ms: crate::wal::now_ms(), result: result.clone() });
            }
        }
    }

    /// Re-arm a completed mutation from the WAL after a restart.
    pub fn restore_done(&mut self, key: String, result: Value, age: Duration, now: Instant) {
        if age <= self.window() {
            if let Some(at) = now.checked_sub(age) {
                let at_ms = crate::wal::now_ms().saturating_sub(age.as_millis() as u64);
                self.done.insert(key, Done { at, at_ms, result });
            }
        }
    }

    pub fn calls(&self) -> u32 {
        self.calls
    }
}

/// No-progress detection from effects, not command strings: a command that fails without changing
/// any file, or a mutating command that changes nothing, is "thrashing". `threshold` of those in a
/// row is stuck, even when every command string is different. Read-only commands that succeed
/// (exploration) and any command that changes files reset the streak.
#[derive(Debug, Clone)]
pub struct NoProgress {
    pub threshold: u32,
    streak: u32,
}

impl NoProgress {
    pub fn new(threshold: u32) -> Self {
        Self { threshold: threshold.max(1), streak: 0 }
    }

    /// Record one command. `exit` is None for a killed/timed-out command. Returns true when stuck.
    pub fn observe(&mut self, exit: Option<i32>, files_changed: bool, mutating: bool) -> bool {
        let failed = exit != Some(0);
        if !files_changed && (failed || mutating) {
            self.streak += 1;
        } else {
            self.streak = 0;
        }
        self.streak >= self.threshold
    }

    pub fn streak(&self) -> u32 {
        self.streak
    }

    pub fn reset(&mut self) {
        self.streak = 0;
    }
}

#[cfg(test)]
mod no_progress_tests {
    use super::*;

    #[test]
    fn different_failing_commands_without_effect_are_stuck() {
        let mut np = NoProgress::new(3);
        assert!(!np.observe(Some(0), false, false), "successful read: exploration");
        assert!(!np.observe(Some(1), false, true));
        assert!(!np.observe(Some(2), false, true));
        assert!(!np.observe(Some(0), true, true), "a change resets");
        assert!(!np.observe(Some(1), false, true));
        assert!(!np.observe(None, false, false));
        assert!(np.observe(Some(127), false, false), "three failures with no effect in a row");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn guard() -> Guard {
        Guard::new(GuardConfig { window_sec: 120, max_identical_reads: 3, max_calls: 10 })
    }

    #[test]
    fn side_effect_from_annotations() {
        let mk = |ann: Value| ToolCard::from_mcp("s", &json!({"name":"t","annotations":ann})).unwrap();
        assert_eq!(SideEffect::of(&mk(json!({"readOnlyHint":true}))), SideEffect::Read);
        assert_eq!(SideEffect::of(&mk(json!({"readOnlyHint":false}))), SideEffect::Mutation);
        assert_eq!(SideEffect::of(&mk(json!({"destructiveHint":true}))), SideEffect::Mutation);
        assert_eq!(SideEffect::of(&mk(Value::Null)), SideEffect::Unknown);
    }

    #[test]
    fn key_ignores_argument_order() {
        assert_eq!(
            Guard::call_key("s", "t", &json!({"a":1,"b":{"x":1,"y":2}})),
            Guard::call_key("s", "t", &json!({"b":{"y":2,"x":1},"a":1}))
        );
    }

    #[test]
    fn duplicate_mutation_is_prevented_until_window_passes() {
        let mut g = guard();
        let t0 = Instant::now();
        let k = Guard::call_key("pay", "refund", &json!({"order":"o1","amount":50}));
        assert_eq!(g.check(&k, SideEffect::Mutation, t0), GuardDecision::Allow);
        assert_eq!(g.check(&k, SideEffect::Mutation, t0), GuardDecision::InFlight);
        g.finish(&k, SideEffect::Mutation, true, &json!({"ok":true}), t0);
        match g.check(&k, SideEffect::Mutation, t0 + Duration::from_secs(5)) {
            GuardDecision::PreventDuplicate { previous, seconds_ago, .. } => {
                assert_eq!(previous, json!({"ok":true}));
                assert_eq!(seconds_ago, 5);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(g.check(&k, SideEffect::Mutation, t0 + Duration::from_secs(121)), GuardDecision::Allow);
    }

    #[test]
    fn failed_mutation_can_be_retried() {
        let mut g = guard();
        let t0 = Instant::now();
        let k = Guard::call_key("pay", "refund", &json!({"order":"o1"}));
        assert_eq!(g.check(&k, SideEffect::Unknown, t0), GuardDecision::Allow);
        g.finish(&k, SideEffect::Unknown, false, &json!({"error":"timeout"}), t0);
        assert_eq!(g.check(&k, SideEffect::Unknown, t0), GuardDecision::Allow);
    }

    #[test]
    fn identical_reads_block_only_when_consecutive() {
        let mut g = guard();
        let t0 = Instant::now();
        let a = Guard::call_key("fs", "list", &json!({"path":"/"}));
        let b = Guard::call_key("fs", "list", &json!({"path":"/tmp"}));
        for _ in 0..3 {
            assert_eq!(g.check(&a, SideEffect::Read, t0), GuardDecision::Allow);
        }
        assert_eq!(g.check(&a, SideEffect::Read, t0), GuardDecision::NoProgress { repeats: 4 });
        // something different happened: the streak resets
        assert_eq!(g.check(&b, SideEffect::Read, t0), GuardDecision::Allow);
        assert_eq!(g.check(&a, SideEffect::Read, t0), GuardDecision::Allow);
    }

    #[test]
    fn budget() {
        let mut g = Guard::new(GuardConfig { window_sec: 120, max_identical_reads: 100, max_calls: 2 });
        let t0 = Instant::now();
        let k = Guard::call_key("s", "t", &json!({}));
        assert_eq!(g.check(&k, SideEffect::Read, t0), GuardDecision::Allow);
        assert_eq!(g.check(&k, SideEffect::Read, t0), GuardDecision::Allow);
        assert_eq!(g.check(&k, SideEffect::Read, t0), GuardDecision::BudgetExceeded { max_calls: 2 });
    }
}
