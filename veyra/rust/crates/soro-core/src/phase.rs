//! Budget and wall-clock phase controller.
//!
//! The run moves EXPLORE -> EXECUTE -> FREEZE deterministically from the budget actually used (the
//! largest of wall-clock, step and token fractions), not from what the model says. Each transition is
//! announced to the model once. In FREEZE, commands matching the freeze deny-list (risky refactors,
//! destructive resets) are refused by the harness, and the agent is told to verify and finish.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Phase {
    Explore,
    Execute,
    Freeze,
}

#[derive(Debug, Clone)]
pub struct PhaseController {
    pub explore_until: f64,
    pub freeze_at: f64,
    current: Phase,
}

/// Default freeze deny-list: substrings of commands refused during FREEZE.
pub const DEFAULT_FREEZE_DENY: &[&str] = &[
    "git reset --hard", "git checkout -- .", "git clean", "git stash", "rm -rf", "rm -r ", "mv src", "find . -delete", "sed -i -e s/.*//",
    "npm install", "pip install", "cargo update", "apt-get install", "apt install",
];

pub fn budget_fraction(elapsed_s: f64, max_wall_s: f64, steps: u32, max_steps: u32, tokens: u64, max_tokens: u64) -> f64 {
    let f = |a: f64, b: f64| if b > 0.0 { a / b } else { 0.0 };
    f(elapsed_s, max_wall_s).max(f(steps as f64, max_steps as f64)).max(f(tokens as f64, max_tokens as f64)).min(1.0)
}

impl PhaseController {
    pub fn new(explore_until: f64, freeze_at: f64) -> Self {
        Self { explore_until, freeze_at, current: Phase::Explore }
    }

    pub fn current(&self) -> Phase {
        self.current
    }

    fn target(&self, frac: f64, made_changes: bool) -> Phase {
        if frac >= self.freeze_at {
            Phase::Freeze
        } else if made_changes || frac >= self.explore_until {
            Phase::Execute
        } else {
            Phase::Explore
        }
    }

    /// Advance (never backwards). Returns the message to inject when the phase changes.
    pub fn tick(&mut self, frac: f64, made_changes: bool) -> Option<(Phase, String)> {
        let t = self.target(frac, made_changes);
        if t <= self.current {
            return None;
        }
        self.current = t;
        let pct = (frac * 100.0).round();
        Some((
            t,
            match t {
                Phase::Explore => unreachable!(),
                Phase::Execute => format!("soro phase EXECUTE ({pct}% of budget used): you have explored enough; make the changes the task needs."),
                Phase::Freeze => format!(
                    "soro phase FREEZE & VERIFY ({pct}% of budget used): stop exploring and refactoring. Destructive or \
                     wide-reaching commands are now refused. Run the task's checks, fix only what they show, and finish."
                ),
            },
        ))
    }

    /// In FREEZE, the deny-list pattern a command matches, if any.
    pub fn blocks<'a>(&self, command: &str, deny: &'a [String]) -> Option<&'a str> {
        if self.current != Phase::Freeze {
            return None;
        }
        let c = command.to_ascii_lowercase();
        deny.iter().find(|p| c.contains(&p.to_ascii_lowercase())).map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_advance_once_and_freeze_blocks_risky_commands() {
        let mut pc = PhaseController::new(0.2, 0.75);
        assert_eq!(pc.tick(0.05, false), None);
        assert_eq!(pc.tick(0.10, true).unwrap().0, Phase::Execute);
        assert_eq!(pc.tick(0.30, true), None);
        let deny: Vec<String> = DEFAULT_FREEZE_DENY.iter().map(|s| s.to_string()).collect();
        assert_eq!(pc.blocks("git reset --hard HEAD", &deny), None, "only during FREEZE");
        assert_eq!(pc.tick(0.76, true).unwrap().0, Phase::Freeze);
        assert_eq!(pc.tick(0.10, false), None, "never goes back");
        assert_eq!(pc.blocks("GIT RESET --HARD HEAD~1", &deny), Some("git reset --hard"));
        assert_eq!(pc.blocks("pytest -q", &deny), None);
        assert!((budget_fraction(30.0, 100.0, 9, 10, 0, 0) - 0.9).abs() < 1e-9);
    }
}
