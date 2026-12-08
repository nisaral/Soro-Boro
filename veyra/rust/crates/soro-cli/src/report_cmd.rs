//! `soro report`: per-workspace observability summary across trace, WAL, and run logs.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use soro_core::Config;

#[derive(Debug, Default, Serialize)]
pub struct SessionReport {
    pub trace_events: usize,
    pub tool_calls: usize,
    pub blocked_calls: usize,
    pub blocked_by_reason: BTreeMap<String, usize>,
    pub find_tools_calls: usize,
    pub top_tools: Vec<(String, usize)>,
    pub wal_records: usize,
    pub wal_intact: bool,
    pub runs_count: usize,
    pub total_steps: u64,
    pub total_compactions: usize,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub estimated_tokens_saved_by_shortlist: u64,
}

pub fn build_report(cfg: &Config) -> SessionReport {
    let mut rep = SessionReport::default();
    let mut tool_freq: BTreeMap<String, usize> = BTreeMap::new();

    if let Ok(raw) = std::fs::read_to_string(&cfg.trace.path) {
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            rep.trace_events += 1;
            let ev = v.get("event").and_then(Value::as_str).unwrap_or_default();
            match ev {
                "call_start" | "hook_pre_tool" => {
                    rep.tool_calls += 1;
                    if let Some(t) = v.get("tool").and_then(Value::as_str) {
                        *tool_freq.entry(t.to_string()).or_insert(0) += 1;
                    }
                }
                "call_blocked" => {
                    rep.blocked_calls += 1;
                    let r = v.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                    *rep.blocked_by_reason.entry(r.to_string()).or_insert(0) += 1;
                }
                "hook_pre_tool_deny"
                | "hook_pre_tool_guard_block"
                | "hook_pre_tool_no_progress"
                | "hook_pre_tool_policy_deny" => {
                    rep.blocked_calls += 1;
                    *rep.blocked_by_reason.entry(ev.to_string()).or_insert(0) += 1;
                }
                "find_tools" => rep.find_tools_calls += 1,
                _ => {}
            }
        }
    }

    let mut ranked: Vec<(String, usize)> = tool_freq.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked.truncate(5);
    rep.top_tools = ranked;

    match soro_core::wal::verify(&cfg.trace.wal) {
        Ok(n) => {
            rep.wal_records = n;
            rep.wal_intact = true;
        }
        Err(_) => {
            rep.wal_intact = false;
            rep.wal_records = soro_core::wal::read_all(&cfg.trace.wal).map(|v| v.len()).unwrap_or(0);
        }
    }

    let runs_dir = cfg
        .trace
        .wal
        .parent()
        .map(|p| p.join("runs"))
        .unwrap_or_else(|| Path::new(".soro").join("runs"));
    if let Ok(rd) = std::fs::read_dir(&runs_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(raw) = std::fs::read_to_string(&p) else {
                continue;
            };
            rep.runs_count += 1;
            let mut catalog_size = 0u64;
            for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                let Ok(v) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                match v.get("event").and_then(Value::as_str) {
                    Some("start") => {
                        catalog_size = v.get("tools_in_catalog").and_then(Value::as_u64).unwrap_or(0);
                    }
                    Some("step") => {
                        rep.total_steps += 1;
                        let offered = v
                            .get("tools_offered")
                            .and_then(Value::as_array)
                            .map(|a| a.len() as u64)
                            .unwrap_or(0);
                        if catalog_size > offered {
                            // Approximate ~180 tokens per avoided full tool schema per step.
                            rep.estimated_tokens_saved_by_shortlist += (catalog_size - offered) * 180;
                        }
                    }
                    Some("usage") => {
                        rep.prompt_tokens += v.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
                        rep.completion_tokens += v.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
                    }
                    Some("compact") => rep.total_compactions += 1,
                    _ => {}
                }
            }
        }
    }
    rep
}

pub fn run(cfg: &Config, json_out: bool) -> Result<()> {
    let rep = build_report(cfg);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&rep)?);
        return Ok(());
    }
    println!(
        "soro report: {} call(s), {} blocked, {} find_tools",
        rep.tool_calls, rep.blocked_calls, rep.find_tools_calls
    );
    if !rep.blocked_by_reason.is_empty() {
        println!("  blocked by reason: {:?}", rep.blocked_by_reason);
    }
    println!(
        "  WAL: {} record(s), hash chain {}",
        rep.wal_records,
        if rep.wal_intact { "intact" } else { "BROKEN" }
    );
    println!(
        "  runs: {} ({} steps, {} compactions, {}+{} tokens, ~{} tokens saved by shortlist)",
        rep.runs_count,
        rep.total_steps,
        rep.total_compactions,
        rep.prompt_tokens,
        rep.completion_tokens,
        rep.estimated_tokens_saved_by_shortlist
    );
    if !rep.top_tools.is_empty() {
        println!("  top tools: {:?}", rep.top_tools);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn aggregates_trace_wal_and_runs() {
        let dir = std::env::temp_dir().join(format!("soro-report-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".soro/runs")).unwrap();
        std::fs::write(
            dir.join(".soro/trace.jsonl"),
            concat!(
                "{\"event\":\"call_start\",\"tool\":\"fs__read_file\"}\n",
                "{\"event\":\"call_blocked\",\"tool\":\"fs__write_file\",\"reason\":\"policy\"}\n"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join(".soro/runs/run-1.jsonl"),
            concat!(
                "{\"event\":\"start\",\"tools_in_catalog\":36}\n",
                "{\"event\":\"step\",\"step\":1,\"tools_offered\":[\"fs__read_file\",\"fs__list_dir\"]}\n",
                "{\"event\":\"usage\",\"prompt_tokens\":500,\"completion_tokens\":50}\n",
                "{\"event\":\"compact\",\"dropped_messages\":4}\n"
            ),
        )
        .unwrap();

        let mut cfg = Config::default();
        cfg.trace.path = dir.join(".soro/trace.jsonl");
        cfg.trace.wal = dir.join(".soro/wal.jsonl");
        let rep = build_report(&cfg);
        assert_eq!(rep.tool_calls, 1);
        assert_eq!(rep.blocked_calls, 1);
        assert_eq!(rep.runs_count, 1);
        assert_eq!(rep.total_compactions, 1);
        assert_eq!(rep.prompt_tokens, 500);
        assert_eq!(rep.estimated_tokens_saved_by_shortlist, (36 - 2) * 180);
        assert!(json!(rep)["wal_intact"].as_bool().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
