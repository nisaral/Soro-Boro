//! `soro` command line.
//!
//!   soro proxy  [-c soro.toml]          serve MCP on stdio, aggregating the configured servers
//!   soro tools  [-c soro.toml]          list every tool with its side-effect class and lock state
//!   soro lock   [-c soro.toml] [--diff] pin current tool definitions into soro.lock (or just show the diff)
//!   soro wal verify [-c soro.toml]      check the WAL hash chain

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use soro_core::{Config, LockCheck, LockFile, SideEffect, ToolCard};
use soro_mcp::proxy::{build_state, serve_stdio};
use soro_mcp::namespaced;
use soro_mcp::upstream::Upstream;

mod client_cmd;
mod hook_cmd;
mod report_cmd;
#[cfg(feature = "agent")]
mod serve_cmd;

#[derive(Parser)]
#[command(name = "soro", version, about = "Guarded, pinned MCP proxy for coding agents")]
struct Cli {
    /// Path to soro.toml
    #[arg(short, long, global = true, default_value = "soro.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Serve MCP on stdio (point your agent's MCP config at `soro proxy`).
    Proxy {
        /// Seconds to wait for each upstream to start and list tools.
        #[arg(long, default_value_t = 30)]
        startup_timeout: u64,
        /// Seconds to wait for a single tool call.
        #[arg(long, default_value_t = 300)]
        call_timeout: u64,
    },
    /// List tools from every configured server.
    Tools {
        #[arg(long)]
        json: bool,
    },
    /// Pin tool definitions into soro.lock.
    ///
    /// With no lock file, pins everything. With one, pins new tools only: tools whose definition
    /// changed keep their old pin (and stay blocked in the proxy) until accepted by name.
    Lock {
        /// Show what would change without writing.
        #[arg(long)]
        diff: bool,
        /// Accept the new definition of a changed tool (or drop a removed one). Name as shown, e.g.
        /// `github__create_issue`. Repeatable.
        #[arg(long, value_name = "TOOL")]
        accept: Vec<String>,
        /// Accept every change and drop every removed tool.
        #[arg(long)]
        accept_all: bool,
    },
    /// Static audit of tool annotations (missing hints, hint conflicts, unflagged destructive tools).
    Audit {
        /// Audit a saved tools/list JSON file instead of the configured servers.
        #[arg(long)]
        tools_json: Option<PathBuf>,
        /// Print the full report as JSON.
        #[arg(long)]
        json: bool,
        /// Exit 1 if any tool is missing hints or has a finding.
        #[arg(long)]
        strict: bool,
    },
    /// Route a request: shortlist -> engine -> execute/ask/abstain (does not run the tool).
    Route {
        /// The request, in plain words.
        request: String,
        /// Override the engine: embed | llm | soro-http (other settings come from [router]).
        #[arg(long)]
        engine: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Run an agent on a task with any OpenAI-compatible model ([run] in soro.toml). Every tool call goes
    /// through soro's lock, guard and WAL; tools that change things need approval.
    #[cfg(feature = "agent")]
    Run {
        /// The task, in plain words (optional when --resume is given).
        #[arg(default_value = "")]
        task: String,
        /// Approve every write without asking.
        #[arg(long)]
        yes: bool,
        /// Approve this tool without asking (repeatable), e.g. --yes-for fs__write_file
        #[arg(long, value_name = "TOOL")]
        yes_for: Vec<String>,
        /// Run reads only; record writes as proposals.
        #[arg(long)]
        plan_only: bool,
        /// Resume an interrupted run ID from `.soro/runs/<RUN_ID>.jsonl`.
        #[arg(long, value_name = "RUN_ID")]
        resume: Option<String>,
        /// Do not persist conversation/arg run logs to `.soro/runs/`.
        #[arg(long, alias = "no-save-run")]
        ephemeral: bool,
        /// Print the run report as JSON.
        #[arg(long)]
        json: bool,
        /// Terminal mode: one `shell` tool, observation digests, checkpoints/rollback, verification gate,
        /// phase controller (`[run.terminal]`). No MCP servers needed.
        #[arg(long)]
        terminal: bool,
        /// Workspace for --terminal (default: [run.terminal].workdir or the current directory).
        #[arg(long)]
        workdir: Option<PathBuf>,
        /// Source documents (text) for citation checks (overrides [run.documents].corpus_dir).
        #[arg(long)]
        corpus: Option<PathBuf>,
        /// Ablation (terminal mode): send every tool output whole, no aging of older outputs.
        #[arg(long)]
        no_aging: bool,
        /// Ablation (terminal mode): no verification gate on finish.
        #[arg(long)]
        no_verifier: bool,
        /// Ablation (terminal mode): no FREEZE & VERIFY phase or deny-list.
        #[arg(long)]
        no_freeze: bool,
        /// Ablation (terminal mode): raw outputs instead of digests (hard cap 30k chars).
        #[arg(long)]
        no_digest: bool,
        /// Ablation (terminal mode): never roll back; only warn, then stop when stuck.
        #[arg(long)]
        no_rollback: bool,
    },
    /// Write-ahead log commands.
    Wal {
        #[command(subcommand)]
        cmd: WalCmd,
    },
    /// Evaluate `[policy]` rules.
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
    /// Gate a coding-agent tool lifecycle hook on stdin/stdout (`PreToolUse` / `PostToolUse`).
    Hook {
        harness: hook_cmd::Harness,
        #[arg(long)]
        stage: Option<hook_cmd::StageArg>,
    },
    /// Initialize Soro proxy & hooks for a coding-agent client (migrating MCP configs safely with backup).
    Init {
        client: client_cmd::Client,
        #[arg(long, default_value = ".")]
        project_dir: PathBuf,
        #[arg(long)]
        soro_bin: Option<String>,
        /// Copy raw server env values directly into soro.toml instead of gitignored `.soro/env/`.
        #[arg(long)]
        copy_env: bool,
    },
    /// Restore a client's pre-Soro config files byte-for-byte from `.soro/backups/`.
    Restore {
        client: client_cmd::Client,
        #[arg(long, default_value = ".")]
        project_dir: PathBuf,
    },
    /// Verify Soro integration, lock, hooks, and WAL health for a client.
    Doctor {
        client: client_cmd::Client,
        #[arg(long, default_value = ".")]
        project_dir: PathBuf,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        strict: bool,
    },
    /// Summarize calls, blocks, WAL status, and token savings across trace/WAL/runs.
    Report {
        #[arg(long)]
        json: bool,
    },
    /// Local HTTP API: /health, /route, /gate, and an OpenAI-compatible /v1/chat/completions that runs
    /// `soro run`. Set SORO_HTTP_TOKEN to require a bearer token.
    #[cfg(feature = "agent")]
    Serve {
        /// Address to bind (keep it on localhost unless you set SORO_HTTP_TOKEN).
        #[arg(long, default_value = "127.0.0.1:8787")]
        http: String,
        /// Write tools that may run without asking (repeatable); all other writes are proposed only.
        #[arg(long, value_name = "TOOL")]
        yes_for: Vec<String>,
    },
    /// MCP stdio server with one tool, `soro_delegate(task)`, that hands a sub-task to `[run.model]`
    /// under soro's gate (for Claude Code, Cursor and other MCP hosts).
    #[cfg(feature = "agent")]
    Delegate {
        /// Serve MCP on stdio (the only mode for now).
        #[arg(long)]
        mcp: bool,
        /// Write tools the delegate may run (repeatable); callers can only narrow this list.
        #[arg(long, value_name = "TOOL")]
        yes_for: Vec<String>,
    },
}

#[derive(Subcommand)]
enum WalCmd {
    /// Verify the hash chain.
    Verify,
}

#[derive(Subcommand)]
enum PolicyCmd {
    /// Replay `.soro/trace.jsonl` (or `--trace`) through `[policy]` rules without running tools.
    Test {
        /// Path to a JSONL trace file (defaults to `trace.path` from soro.toml).
        #[arg(long)]
        trace: Option<PathBuf>,
        /// Print full JSON report.
        #[arg(long)]
        json: bool,
    },
}

async fn collect_tools(cfg: &Config) -> Result<Vec<ToolCard>> {
    let mut all = Vec::new();
    for s in &cfg.servers {
        let up = Upstream::spawn(s, Duration::from_secs(30)).await?;
        all.extend(up.list_tools(Duration::from_secs(30)).await?);
    }
    Ok(all)
}

fn effect_str(e: SideEffect) -> &'static str {
    match e {
        SideEffect::Read => "read",
        SideEffect::Mutation => "mutation",
        SideEffect::Unknown => "unknown (treated as mutation)",
    }
}

fn print_audit(reports: &[(String, soro_core::audit::AuditReport)], json: bool, strict: bool) -> Result<()> {
    if json {
        let m: serde_json::Map<String, serde_json::Value> =
            reports.iter().map(|(n, r)| (n.clone(), serde_json::to_value(r).unwrap())).collect();
        println!("{}", serde_json::to_string_pretty(&m)?);
    } else {
        for (server, r) in reports {
            println!(
                "{server}: {} tools, {} missing hints, {} hint conflicts, {} destructive but unflagged, {} injection warning(s)",
                r.total_tools, r.missing_hint_count, r.hint_conflict_count, r.destructive_unflagged_count, r.injection_count
            );
            for t in r.tool_audits.iter().filter(|t| !t.findings.is_empty()) {
                for f in &t.findings {
                    println!("  {:<32} {f}", t.name);
                }
            }
        }
    }
    let dirty = reports.iter().any(|(_, r)| r.tool_audits.iter().any(|t| !t.findings.is_empty()));
    if strict && dirty {
        std::process::exit(1);
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Cmd::Audit { tools_json: Some(path), json, strict } = &cli.cmd {
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        let tools = v.pointer("/result/tools").or_else(|| v.get("tools")).unwrap_or(&v);
        let tools = tools.as_array().cloned().unwrap_or_default();
        let report = soro_core::audit::audit_tools("file", &tools);
        return print_audit(&[("file".into(), report)], *json, *strict);
    }
    match &cli.cmd {
        Cmd::Hook { harness, stage } => hook_cmd::run(*harness, *stage, &cli.config),
        Cmd::Init { client, project_dir, soro_bin, copy_env } => {
            return client_cmd::run_init(*client, project_dir, soro_bin.as_deref(), *copy_env)
        }
        Cmd::Restore { client, project_dir } => return client_cmd::run_restore(*client, project_dir),
        Cmd::Doctor { client, project_dir, json, strict } => return client_cmd::run_doctor(*client, project_dir, *json, *strict),
        _ => {}
    }
    let cfg = Config::load(&cli.config)?;
    match cli.cmd {
        Cmd::Audit { json, strict, .. } => {
            let mut reports = Vec::new();
            let mut all_cards = Vec::new();
            for s in &cfg.servers {
                let up = Upstream::spawn(s, Duration::from_secs(30)).await?;
                let raw = up.list_tools_raw(Duration::from_secs(30)).await?;
                for r in &raw {
                    if let Some(c) = ToolCard::from_mcp(&s.name, r) {
                        all_cards.push(c);
                    }
                }
                reports.push((s.name.clone(), soro_core::audit::audit_tools(&s.name, &raw)));
            }
            let shadows = soro_core::audit::detect_cross_server_shadowing(&all_cards);
            if !json && !shadows.is_empty() {
                println!("cross-server shadowing ({} finding(s)):", shadows.len());
                for sh in &shadows {
                    println!("  [{}] {} <-> {}: {}", sh.kind, sh.tool_a, sh.tool_b, sh.detail);
                }
            }
            print_audit(&reports, json, strict)?;
            if strict && !shadows.is_empty() {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Proxy { startup_timeout, call_timeout } => {
            if cfg.servers.is_empty() {
                bail!("no [[server]] entries in {}", cli.config.display());
            }
            let state = build_state(&cfg, Duration::from_secs(startup_timeout), Duration::from_secs(call_timeout)).await?;
            let visible = state.tools.values().filter(|t| t.blocked.is_none()).count();
            eprintln!(
                "soro: serving {visible} tools from {} servers ({} hidden by soro.lock)",
                state.upstreams.len(),
                state.tools.len() - visible
            );
            serve_stdio(Arc::new(state)).await
        }
        Cmd::Tools { json } => {
            let tools = collect_tools(&cfg).await?;
            let lock = LockFile::load(&cfg.lock.path)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&tools)?);
                return Ok(());
            }
            for t in &tools {
                let state = match lock.as_ref().map(|l| l.check(t)) {
                    None => "unpinned",
                    Some(LockCheck::Ok) => "pinned",
                    Some(LockCheck::New) => "NEW",
                    Some(LockCheck::Changed { .. }) => "CHANGED",
                };
                println!("{:<40} {:<30} {}", format!("{}__{}", t.server, t.name), effect_str(SideEffect::of(t)), state);
            }
            let unknown = tools.iter().filter(|t| SideEffect::of(t) == SideEffect::Unknown).count();
            eprintln!("{} tools, {} without readOnlyHint/destructiveHint", tools.len(), unknown);
            Ok(())
        }
        Cmd::Lock { diff, accept, accept_all } => {
            let tools = collect_tools(&cfg).await?;
            for t in &tools {
                for f in soro_core::audit::scan_tool_injection(t) {
                    eprintln!("soro lock WARNING [{}]: {f}", namespaced(&t.server, &t.name));
                }
            }
            for sh in soro_core::audit::detect_cross_server_shadowing(&tools) {
                eprintln!("soro lock WARNING [{}]: {} <-> {}: {}", sh.kind, sh.tool_a, sh.tool_b, sh.detail);
            }
            let Some(mut lock) = LockFile::load(&cfg.lock.path)? else {
                println!("no lock file yet; {} tools would be pinned", tools.len());
                if !diff {
                    LockFile::from_tools(&tools).save(&cfg.lock.path)?;
                    println!("wrote {} ({} tools)", cfg.lock.path.display(), tools.len());
                }
                return Ok(());
            };
            let accepted = |server: &str, name: &str| {
                accept_all || accept.iter().any(|a| *a == namespaced(server, name) || *a == format!("{server}__{name}"))
            };
            let (mut written, mut pending) = (0, Vec::new());
            for t in &tools {
                let shown = namespaced(&t.server, &t.name);
                match lock.check(t) {
                    LockCheck::Ok => {}
                    LockCheck::New => {
                        println!("+ {shown}");
                        lock.pin(t);
                        written += 1;
                    }
                    LockCheck::Changed { diff: d } => {
                        println!("~ {shown}\n{d}");
                        if accepted(&t.server, &t.name) {
                            lock.pin(t);
                            written += 1;
                        } else {
                            pending.push(shown);
                        }
                    }
                }
            }
            for s in &cfg.servers {
                let offered: Vec<ToolCard> = tools.iter().filter(|t| t.server == s.name).cloned().collect();
                for gone in LockFile::removed(&lock.clone(), &s.name, &offered) {
                    let shown = namespaced(&s.name, &gone);
                    println!("- {shown} (no longer offered)");
                    if accepted(&s.name, &gone) {
                        lock.unpin(&s.name, &gone);
                        written += 1;
                    } else {
                        pending.push(shown);
                    }
                }
            }
            for a in &accept {
                if !tools.iter().any(|t| *a == namespaced(&t.server, &t.name)) && !pending.contains(a) {
                    eprintln!("warning: --accept {a}: no such tool");
                }
            }
            if !diff && written > 0 {
                lock.save(&cfg.lock.path)?;
                println!("wrote {} ({written} entries updated)", cfg.lock.path.display());
            } else if written == 0 && pending.is_empty() {
                println!("{} is up to date", cfg.lock.path.display());
            }
            if !pending.is_empty() {
                println!(
                    "{} change(s) not accepted; those tools stay blocked in the proxy. Review the diff above, then:\n  soro lock --accept {}",
                    pending.len(),
                    pending.join(" --accept ")
                );
            }
            Ok(())
        }
        Cmd::Route { request, engine, json } => {
            let mut raw = cfg.router.clone().unwrap_or_else(|| serde_json::json!({}));
            if let Some(e) = engine {
                raw["engine"] = e.into();
            }
            let rcfg = soro_route::router::router_config(Some(&raw))?;
            let tools: Vec<soro_route::router::RouteTool> = collect_tools(&cfg)
                .await?
                .into_iter()
                .map(|c| soro_route::router::RouteTool { name: namespaced(&c.server, &c.name), effect: SideEffect::of(&c), card: c })
                .collect();
            let router = soro_route::router::Router::new(rcfg, tools);
            let t = std::time::Instant::now();
            let res = router.route(&request)?;
            let ms = t.elapsed().as_millis();
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("decision: {}", serde_json::to_string(&res.decision)?);
                println!("engine:   {} (confidence {:.3}){}", res.pick.engine, res.pick.confidence,
                         res.pick.note.as_ref().map(|n| format!("  [{n}]")).unwrap_or_default());
                println!("shortlist ({}, top 5 of {}):", res.shortlist_stage, res.shortlist.len());
                for (n, s) in res.shortlist.iter().take(5) {
                    println!("  {s:>7.3}  {n}");
                }
                eprintln!("{ms} ms");
            }
            Ok(())
        }
        #[cfg(feature = "agent")]
        Cmd::Run { task, yes, yes_for, plan_only, resume, ephemeral, json, terminal, workdir, corpus, no_aging, no_verifier, no_freeze, no_digest, no_rollback } => {
            use std::io::IsTerminal;
            if task.trim().is_empty() && resume.is_none() {
                bail!("provide a task or `--resume <RUN_ID>`");
            }
            let mut rcfg = soro_run::run_config(cfg.run.as_ref())?;
            if let Some(c) = corpus {
                rcfg.documents.corpus_dir = Some(c);
            }
            if terminal {
                if let Some(w) = workdir {
                    rcfg.terminal.workdir = Some(w);
                }
                let t = &mut rcfg.terminal;
                t.aging &= !no_aging;
                t.verify &= !no_verifier;
                t.freeze &= !no_freeze;
                t.digest &= !no_digest;
                t.rollback &= !no_rollback;
                let corpus = match &rcfg.documents.corpus_dir {
                    Some(d) => Some(soro_run::cite::Corpus::load(d)?),
                    None => None,
                };
                let approval = soro_run::Approval { yes_all: yes, yes_for, plan_only, interactive: std::io::stdin().is_terminal() };
                let runs_dir = cfg.trace.wal.parent().map(|p| p.join("runs")).unwrap_or_else(|| PathBuf::from(".soro/runs"));
                let term = rcfg.terminal.clone();
                let rep = soro_run::terminal::TerminalRun {
                    cfg: rcfg, term, approval, policy: &cfg.policy, wal_path: cfg.trace.wal.clone(), runs_dir, ephemeral, corpus, resume,
                }
                .run(&task)
                .await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&rep)?);
                } else {
                    println!("{:?}", rep.outcome);
                }
                return Ok(());
            }
            let state = build_state(&cfg, Duration::from_secs(30), Duration::from_secs(300)).await?;
            if !cfg.servers.is_empty() && state.tools.is_empty() {
                bail!("all configured MCP servers failed to start or returned 0 tools");
            }
            let approval = soro_run::Approval { yes_all: yes, yes_for, plan_only, interactive: std::io::stdin().is_terminal() };
            let runs_dir = cfg.trace.wal.parent().map(|p| p.join("runs")).unwrap_or_else(|| PathBuf::from(".soro/runs"));
            let rep = soro_run::run_task_with_options(
                Arc::new(state),
                cfg.router.as_ref(),
                rcfg,
                approval,
                &task,
                &runs_dir,
                resume.as_deref(),
                ephemeral,
            )
            .await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                match &rep.outcome {
                    soro_run::Outcome::Done { answer } => println!("{answer}"),
                    other => println!("soro run stopped: {}", serde_json::to_string(other)?),
                }
                let log_desc = rep
                    .log
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "ephemeral (not saved)".into());
                eprintln!(
                    "\n[{} steps, {} tool calls, writes run {:?}, declined {:?}, proposed {}; {} tokens; log {}]",
                    rep.steps, rep.tool_calls, rep.writes_run, rep.writes_declined, rep.writes_proposed.len(),
                    rep.prompt_tokens + rep.completion_tokens, log_desc
                );
            }
            Ok(())
        }
        Cmd::Wal { cmd: WalCmd::Verify } => {
            let n = soro_core::wal::verify(&cfg.trace.wal)?;
            println!("{}: {n} records, hash chain intact", cfg.trace.wal.display());
            Ok(())
        }
        Cmd::Report { json } => report_cmd::run(&cfg, json),
        #[cfg(feature = "agent")]
        Cmd::Serve { http, yes_for } => serve_cmd::serve_http(cfg, &http, yes_for).await,
        #[cfg(feature = "agent")]
        Cmd::Delegate { mcp, yes_for } => {
            if !mcp {
                bail!("use `soro delegate --mcp` (MCP over stdio)");
            }
            serve_cmd::serve_delegate_mcp(cfg, yes_for).await
        }
        Cmd::Policy { cmd: PolicyCmd::Test { trace, json } } => {
            let trace_path = trace.unwrap_or_else(|| cfg.trace.path.clone());
            let rep = cfg.policy.replay_trace(&trace_path)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rep)?);
            } else {
                println!(
                    "policy test ({}): {} evaluated | allow {} | ask {} | deny {} | default {}",
                    trace_path.display(),
                    rep.evaluated,
                    rep.allowed,
                    rep.asked,
                    rep.denied,
                    rep.defaulted
                );
                for f in &rep.findings {
                    println!(
                        "  L{:<4} {:<32} {:<7} {}",
                        f.line,
                        f.tool,
                        f.outcome,
                        f.reason.as_deref().unwrap_or("-")
                    );
                }
            }
            Ok(())
        }
        Cmd::Hook { .. } | Cmd::Init { .. } | Cmd::Restore { .. } | Cmd::Doctor { .. } => unreachable!(),
    }
}
