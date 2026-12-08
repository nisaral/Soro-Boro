//! Client integration lifecycle (`soro init`, `soro restore`, `soro doctor`) across MCP hosts.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use soro_core::{Config, LockFile};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Client {
    ClaudeCode,
    Cursor,
    Vscode,
    Windsurf,
    Zed,
    Continue,
    Cline,
    Opencode,
    Codex,
    Gemini,
    Goose,
    ClaudeDesktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientFormat {
    /// Standard JSON `{ "<root_key>": { "<name>": { "command": "...", "args": [...], "env": {...} } } }`
    JsonStandard { root_key: &'static str },
    /// Zed `.zed/settings.json` `{ "context_servers": { "<name>": { "command": { "path": "...", "args": [...] } } } }`
    ZedJson,
    /// OpenCode `opencode.json` `{ "mcp": { "<name>": { "type": "local", "command": ["...", "..."], "enabled": true } } }`
    OpencodeJson,
    /// Codex `.codex/config.toml` `[mcp_servers.<name>]`
    CodexToml,
    /// Continue `.continue/mcpServers/soro.yaml`
    ContinueYaml,
    /// Goose `.config/goose/config.yaml`
    GooseYaml,
}

#[derive(Debug, Clone, Copy)]
struct ClientSpec {
    slug: &'static str,
    mcp_rel: &'static str,
    hooks_rel: Option<&'static str>,
    format: ClientFormat,
    experimental: bool,
}

impl Client {
    fn spec(self) -> ClientSpec {
        match self {
            Client::ClaudeCode => ClientSpec {
                slug: "claude-code",
                mcp_rel: ".mcp.json",
                hooks_rel: Some(".claude/settings.json"),
                format: ClientFormat::JsonStandard { root_key: "mcpServers" },
                experimental: false,
            },
            Client::Cursor => ClientSpec {
                slug: "cursor",
                mcp_rel: ".cursor/mcp.json",
                hooks_rel: None,
                format: ClientFormat::JsonStandard { root_key: "mcpServers" },
                experimental: true,
            },
            Client::Vscode => ClientSpec {
                slug: "vscode",
                mcp_rel: ".vscode/mcp.json",
                hooks_rel: None,
                format: ClientFormat::JsonStandard { root_key: "servers" },
                experimental: true,
            },
            Client::Windsurf => ClientSpec {
                slug: "windsurf",
                mcp_rel: ".windsurf/mcp.json",
                hooks_rel: None,
                format: ClientFormat::JsonStandard { root_key: "mcpServers" },
                experimental: true,
            },
            Client::Zed => ClientSpec {
                slug: "zed",
                mcp_rel: ".zed/settings.json",
                hooks_rel: None,
                format: ClientFormat::ZedJson,
                experimental: true,
            },
            Client::Continue => ClientSpec {
                slug: "continue",
                mcp_rel: ".continue/mcpServers/soro.yaml",
                hooks_rel: None,
                format: ClientFormat::ContinueYaml,
                experimental: true,
            },
            Client::Cline => ClientSpec {
                slug: "cline",
                mcp_rel: ".cline/mcp_settings.json",
                hooks_rel: None,
                format: ClientFormat::JsonStandard { root_key: "mcpServers" },
                experimental: true,
            },
            Client::Opencode => ClientSpec {
                slug: "opencode",
                mcp_rel: "opencode.json",
                hooks_rel: None,
                format: ClientFormat::OpencodeJson,
                experimental: true,
            },
            Client::Codex => ClientSpec {
                slug: "codex",
                mcp_rel: ".codex/config.toml",
                hooks_rel: None,
                format: ClientFormat::CodexToml,
                experimental: true,
            },
            Client::Gemini => ClientSpec {
                slug: "gemini",
                mcp_rel: ".gemini/settings.json",
                hooks_rel: None,
                format: ClientFormat::JsonStandard { root_key: "mcpServers" },
                experimental: true,
            },
            Client::Goose => ClientSpec {
                slug: "goose",
                mcp_rel: ".config/goose/config.yaml",
                hooks_rel: None,
                format: ClientFormat::GooseYaml,
                experimental: true,
            },
            Client::ClaudeDesktop => ClientSpec {
                slug: "claude-desktop",
                mcp_rel: "claude_desktop_config.json",
                hooks_rel: None,
                format: ClientFormat::JsonStandard { root_key: "mcpServers" },
                experimental: true,
            },
        }
    }
}

#[derive(Debug, Clone)]
struct ExtractedServer {
    command: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupEntry {
    target_rel: String,
    backup_file: String,
    existed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupManifest {
    client: String,
    entries: Vec<BackupEntry>,
}

fn backup_dir(project_dir: &Path, slug: &str) -> PathBuf {
    project_dir.join(".soro").join("backups").join(slug)
}

fn snapshot_originals(project_dir: &Path, slug: &str, targets: &[&str]) -> Result<()> {
    let bdir = backup_dir(project_dir, slug);
    let manifest_path = bdir.join("manifest.json");
    if manifest_path.exists() {
        // Preserve original pre-Soro snapshot if already initialized.
        return Ok(());
    }
    std::fs::create_dir_all(&bdir)?;
    let mut entries = Vec::new();
    for (idx, rel) in targets.iter().enumerate() {
        let p = project_dir.join(rel);
        let bak_name = format!("{idx}.bak");
        let existed = p.exists();
        if existed {
            let bytes = std::fs::read(&p).with_context(|| format!("reading {}", p.display()))?;
            std::fs::write(bdir.join(&bak_name), bytes)?;
        }
        entries.push(BackupEntry {
            target_rel: (*rel).to_string(),
            backup_file: bak_name,
            existed,
        });
    }
    std::fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&BackupManifest { client: slug.into(), entries })?,
    )?;
    Ok(())
}

fn set_private_dir_perms(_dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_dir, std::fs::Permissions::from_mode(0o700));
    }
}

fn set_private_file_perms(_file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(_file, std::fs::Permissions::from_mode(0o600));
    }
}

fn write_gitignored_env_file(abs_proj: &Path, server: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let env_dir = abs_proj.join(".soro").join("env");
    std::fs::create_dir_all(&env_dir)?;
    set_private_dir_perms(&env_dir);
    let safe_name: String = server
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let rel = format!(".soro/env/{safe_name}.env");
    let full = abs_proj.join(&rel);
    let mut body = String::from("# Migrated by `soro init` (kept out of soro.toml to prevent accidental git commits).\n");
    for (k, v) in env {
        body.push_str(&format!("{k}={}\n", serde_json::to_string(v)?));
    }
    std::fs::write(&full, body)?;
    set_private_file_perms(&full);
    Ok(rel)
}

fn ensure_soro_gitignored(abs_proj: &Path) -> Result<()> {
    let gi = abs_proj.join(".gitignore");
    let existing = if gi.exists() { std::fs::read_to_string(&gi)? } else { String::new() };
    let already = existing.lines().any(|l| {
        let t = l.trim();
        t == ".soro/" || t == ".soro" || t == "/.soro/" || t == "/.soro"
    });
    if !already {
        let mut out = existing;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(".soro/\n");
        std::fs::write(&gi, out)?;
    }
    Ok(())
}

fn toml_server_block(
    abs_proj: &Path,
    name: &str,
    srv: &ExtractedServer,
    copy_env: bool,
) -> Result<(String, Option<String>)> {
    let mut out = format!(
        "\n[[server]]\nname = {}\ncommand = {}\nargs = {}\n",
        toml::Value::String(name.to_string()),
        toml::Value::String(srv.command.clone()),
        toml::Value::Array(srv.args.iter().cloned().map(toml::Value::String).collect())
    );
    let mut isolated_path = None;
    if !srv.env.is_empty() {
        if copy_env {
            out.push_str("[server.env]\n");
            for (k, v) in &srv.env {
                out.push_str(&format!("{k} = {}\n", toml::Value::String(v.clone())));
            }
        } else {
            let rel = write_gitignored_env_file(abs_proj, name, &srv.env)?;
            out.push_str(&format!("env_file = {}\n", toml::Value::String(rel.clone())));
            isolated_path = Some(rel);
        }
    }
    Ok((out, isolated_path))
}

fn extract_json_standard_server(def: &Value) -> Option<ExtractedServer> {
    let command = def.get("command").and_then(Value::as_str)?.to_string();
    let args = def
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
        .unwrap_or_default();
    let mut env = BTreeMap::new();
    if let Some(obj) = def.get("env").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(vs) = v.as_str() {
                env.insert(k.clone(), vs.to_string());
            }
        }
    }
    Some(ExtractedServer { command, args, env })
}

fn extract_zed_server(def: &Value) -> Option<ExtractedServer> {
    if let Some(cmd_obj) = def.get("command").and_then(Value::as_object) {
        let command = cmd_obj.get("path").and_then(Value::as_str)?.to_string();
        let args = cmd_obj
            .get("args")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(ToString::to_string).collect())
            .unwrap_or_default();
        let mut env = BTreeMap::new();
        if let Some(obj) = cmd_obj.get("env").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(vs) = v.as_str() {
                    env.insert(k.clone(), vs.to_string());
                }
            }
        }
        return Some(ExtractedServer { command, args, env });
    }
    extract_json_standard_server(def)
}

fn extract_opencode_server(def: &Value) -> Option<ExtractedServer> {
    let arr = def.get("command").and_then(Value::as_array)?;
    let command = arr.first().and_then(Value::as_str)?.to_string();
    let args = arr.iter().skip(1).filter_map(Value::as_str).map(ToString::to_string).collect();
    let mut env = BTreeMap::new();
    if let Some(obj) = def.get("environment").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(vs) = v.as_str() {
                env.insert(k.clone(), vs.to_string());
            }
        }
    }
    Some(ExtractedServer { command, args, env })
}

fn yaml_unquote(raw: &str) -> String {
    let t = raw.trim();
    if t.starts_with('"') && t.ends_with('"') && t.len() >= 2 {
        serde_json::from_str::<String>(t).unwrap_or_else(|_| t[1..t.len() - 1].to_string())
    } else if t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2 {
        t[1..t.len() - 1].replace("''", "'")
    } else {
        t.to_string()
    }
}

fn yaml_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| format!("\"{}\"", s.replace('"', "\\\"")))
}

fn parse_yaml_servers(text: &str) -> BTreeMap<String, ExtractedServer> {
    // Lightweight parser for Continue (`mcpServers:` list) and Goose (`extensions:` map).
    let mut out = BTreeMap::new();
    let mut section: Option<&str> = None;
    let mut cur_name: Option<String> = None;
    let mut cur_cmd: Option<String> = None;
    let mut cur_args: Vec<String> = Vec::new();
    let mut in_args = false;

    let flush = |out: &mut BTreeMap<String, ExtractedServer>,
                 name: &mut Option<String>,
                 cmd: &mut Option<String>,
                 args: &mut Vec<String>| {
        if let (Some(n), Some(c)) = (name.take(), cmd.take()) {
            if n != "soro" {
                out.insert(
                    n,
                    ExtractedServer {
                        command: c,
                        args: std::mem::take(args),
                        env: BTreeMap::new(),
                    },
                );
            }
        }
        args.clear();
    };

    for raw_line in text.lines() {
        let indent = raw_line.len() - raw_line.trim_start().len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if indent == 0 {
            flush(&mut out, &mut cur_name, &mut cur_cmd, &mut cur_args);
            in_args = false;
            if trimmed == "mcpServers:" {
                section = Some("continue");
            } else if trimmed == "extensions:" {
                section = Some("goose");
            } else {
                section = None;
            }
            continue;
        }
        match section {
            Some("continue") => {
                if let Some(rest) = trimmed.strip_prefix("- name:") {
                    flush(&mut out, &mut cur_name, &mut cur_cmd, &mut cur_args);
                    cur_name = Some(yaml_unquote(rest));
                    in_args = false;
                } else if let Some(rest) = trimmed.strip_prefix("command:") {
                    cur_cmd = Some(yaml_unquote(rest));
                    in_args = false;
                } else if trimmed == "args:" {
                    in_args = true;
                } else if let Some(rest) = trimmed.strip_prefix("args:") {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(rest.trim()) {
                        cur_args = arr;
                    }
                    in_args = false;
                } else if in_args && trimmed.starts_with('-') {
                    cur_args.push(yaml_unquote(trimmed.trim_start_matches('-')));
                } else {
                    in_args = false;
                }
            }
            Some("goose") => {
                if indent == 2 && trimmed.ends_with(':') {
                    flush(&mut out, &mut cur_name, &mut cur_cmd, &mut cur_args);
                    cur_name = Some(trimmed.trim_end_matches(':').trim().to_string());
                    in_args = false;
                } else if let Some(rest) = trimmed.strip_prefix("cmd:").or_else(|| trimmed.strip_prefix("command:")) {
                    cur_cmd = Some(yaml_unquote(rest));
                    in_args = false;
                } else if trimmed == "args:" {
                    in_args = true;
                } else if let Some(rest) = trimmed.strip_prefix("args:") {
                    if let Ok(arr) = serde_json::from_str::<Vec<String>>(rest.trim()) {
                        cur_args = arr;
                    }
                    in_args = false;
                } else if in_args && trimmed.starts_with('-') {
                    cur_args.push(yaml_unquote(trimmed.trim_start_matches('-')));
                } else {
                    in_args = false;
                }
            }
            _ => {}
        }
    }
    flush(&mut out, &mut cur_name, &mut cur_cmd, &mut cur_args);
    out
}

fn migrate_and_write_client_config(
    spec: ClientSpec,
    mcp_path: &Path,
    bin_cmd: &str,
    toml_str: &str,
) -> Result<BTreeMap<String, ExtractedServer>> {
    if let Some(parent) = mcp_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let existing_raw = if mcp_path.exists() {
        Some(std::fs::read_to_string(mcp_path).with_context(|| format!("reading {}", mcp_path.display()))?)
    } else {
        None
    };

    let mut migrated = BTreeMap::new();
    let proxy_args = ["-c", toml_str, "proxy"];

    match spec.format {
        ClientFormat::JsonStandard { root_key } => {
            let mut root: Value = match &existing_raw {
                Some(s) => serde_json::from_str(s).with_context(|| format!("parsing {}", mcp_path.display()))?,
                None => json!({}),
            };
            if !root.is_object() {
                root = json!({});
            }
            if let Some(servers) = root.get(root_key).and_then(Value::as_object) {
                for (name, def) in servers {
                    if name != "soro" {
                        if let Some(srv) = extract_json_standard_server(def) {
                            migrated.insert(name.clone(), srv);
                        }
                    }
                }
            }
            root[root_key] = json!({
                "soro": {
                    "command": bin_cmd,
                    "args": proxy_args
                }
            });
            std::fs::write(mcp_path, serde_json::to_string_pretty(&root)? + "\n")?;
        }
        ClientFormat::ZedJson => {
            let mut root: Value = match &existing_raw {
                Some(s) => serde_json::from_str(s).with_context(|| format!("parsing {}", mcp_path.display()))?,
                None => json!({}),
            };
            if !root.is_object() {
                root = json!({});
            }
            if let Some(servers) = root.get("context_servers").and_then(Value::as_object) {
                for (name, def) in servers {
                    if name != "soro" {
                        if let Some(srv) = extract_zed_server(def) {
                            migrated.insert(name.clone(), srv);
                        }
                    }
                }
            }
            root["context_servers"] = json!({
                "soro": {
                    "command": {
                        "path": bin_cmd,
                        "args": proxy_args
                    },
                    "settings": {}
                }
            });
            std::fs::write(mcp_path, serde_json::to_string_pretty(&root)? + "\n")?;
        }
        ClientFormat::OpencodeJson => {
            let mut root: Value = match &existing_raw {
                Some(s) => serde_json::from_str(s).with_context(|| format!("parsing {}", mcp_path.display()))?,
                None => json!({}),
            };
            if !root.is_object() {
                root = json!({});
            }
            if let Some(servers) = root.get("mcp").and_then(Value::as_object) {
                for (name, def) in servers {
                    if name != "soro" {
                        if let Some(srv) = extract_opencode_server(def) {
                            migrated.insert(name.clone(), srv);
                        }
                    }
                }
            }
            root["mcp"] = json!({
                "soro": {
                    "type": "local",
                    "command": [bin_cmd, "-c", toml_str, "proxy"],
                    "enabled": true
                }
            });
            std::fs::write(mcp_path, serde_json::to_string_pretty(&root)? + "\n")?;
        }
        ClientFormat::CodexToml => {
            let mut doc: toml::map::Map<String, toml::Value> = match &existing_raw {
                Some(s) => toml::from_str(s).with_context(|| format!("parsing {}", mcp_path.display()))?,
                None => toml::map::Map::new(),
            };
            if let Some(toml::Value::Table(servers)) = doc.get("mcp_servers") {
                for (name, def) in servers {
                    if name == "soro" {
                        continue;
                    }
                    if let Some(tbl) = def.as_table() {
                        if let Some(cmd) = tbl.get("command").and_then(toml::Value::as_str) {
                            let args = tbl
                                .get("args")
                                .and_then(toml::Value::as_array)
                                .map(|a| a.iter().filter_map(toml::Value::as_str).map(ToString::to_string).collect())
                                .unwrap_or_default();
                            let mut env = BTreeMap::new();
                            if let Some(et) = tbl.get("env").and_then(toml::Value::as_table) {
                                for (ek, ev) in et {
                                    if let Some(vs) = ev.as_str() {
                                        env.insert(ek.clone(), vs.to_string());
                                    }
                                }
                            }
                            migrated.insert(
                                name.clone(),
                                ExtractedServer { command: cmd.to_string(), args, env },
                            );
                        }
                    }
                }
            }
            let mut soro_tbl = toml::map::Map::new();
            soro_tbl.insert("command".into(), toml::Value::String(bin_cmd.to_string()));
            soro_tbl.insert(
                "args".into(),
                toml::Value::Array(proxy_args.iter().map(|s| toml::Value::String((*s).into())).collect()),
            );
            let mut mcp_servers = toml::map::Map::new();
            mcp_servers.insert("soro".into(), toml::Value::Table(soro_tbl));
            doc.insert("mcp_servers".into(), toml::Value::Table(mcp_servers));
            std::fs::write(mcp_path, toml::to_string_pretty(&toml::Value::Table(doc))?)?;
        }
        ClientFormat::ContinueYaml => {
            if let Some(raw) = &existing_raw {
                migrated = parse_yaml_servers(raw);
            }
            let yaml = format!(
                "name: soro\nversion: 0.0.1\nschema: v1\nmcpServers:\n  - name: soro\n    command: {}\n    args:\n      - \"-c\"\n      - {}\n      - \"proxy\"\n",
                yaml_quote(bin_cmd),
                yaml_quote(toml_str)
            );
            std::fs::write(mcp_path, yaml)?;
        }
        ClientFormat::GooseYaml => {
            let mut preserved_header = Vec::new();
            if let Some(raw) = &existing_raw {
                migrated = parse_yaml_servers(raw);
                let mut skip_extensions = false;
                for line in raw.lines() {
                    let indent = line.len() - line.trim_start().len();
                    let trimmed = line.trim();
                    if indent == 0 && !trimmed.is_empty() && !trimmed.starts_with('#') {
                        skip_extensions = trimmed == "extensions:";
                    }
                    if !skip_extensions {
                        preserved_header.push(line);
                    }
                }
            }
            let mut yaml = if preserved_header.is_empty() {
                String::new()
            } else {
                format!("{}\n", preserved_header.join("\n"))
            };
            yaml.push_str(&format!(
                "extensions:\n  soro:\n    name: soro\n    type: stdio\n    enabled: true\n    cmd: {}\n    args:\n      - \"-c\"\n      - {}\n      - \"proxy\"\n",
                yaml_quote(bin_cmd),
                yaml_quote(toml_str)
            ));
            std::fs::write(mcp_path, yaml)?;
        }
    }
    Ok(migrated)
}

fn check_client_config_registered(spec: ClientSpec, mcp_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(mcp_path) else {
        return false;
    };
    match spec.format {
        ClientFormat::JsonStandard { root_key } => serde_json::from_str::<Value>(&raw)
            .ok()
            .is_some_and(|v| v.get(root_key).and_then(|s| s.get("soro")).and_then(|s| s.get("command")).is_some()),
        ClientFormat::ZedJson => serde_json::from_str::<Value>(&raw)
            .ok()
            .is_some_and(|v| v.pointer("/context_servers/soro/command/path").is_some()),
        ClientFormat::OpencodeJson => serde_json::from_str::<Value>(&raw)
            .ok()
            .is_some_and(|v| v.pointer("/mcp/soro/command").and_then(Value::as_array).is_some_and(|a| !a.is_empty())),
        ClientFormat::CodexToml => toml::from_str::<toml::Value>(&raw)
            .ok()
            .and_then(|v| v.get("mcp_servers")?.get("soro")?.get("command").cloned())
            .is_some(),
        ClientFormat::ContinueYaml => raw.contains("mcpServers:") && raw.contains("name: soro") && raw.contains("command:"),
        ClientFormat::GooseYaml => raw.contains("extensions:") && raw.contains("soro:") && raw.contains("cmd:"),
    }
}

fn is_soro_hook_entry(entry: &Value) -> bool {
    entry
        .get("hooks")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|h| {
                h.get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.contains("hook claude-code") || c.contains("soro"))
            })
        })
}

pub fn run_init(client: Client, project_dir: &Path, soro_bin: Option<&str>, copy_env: bool) -> Result<()> {
    let spec = client.spec();
    let abs_proj = plain_canonical(project_dir);
    let mut backup_targets = vec![spec.mcp_rel, "soro.toml", ".gitignore"];
    if let Some(h) = spec.hooks_rel {
        backup_targets.push(h);
    }
    snapshot_originals(&abs_proj, spec.slug, &backup_targets)?;

    let bin_cmd = match soro_bin {
        Some(s) => s.to_string(),
        None => std::env::current_exe()
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "soro".to_string()),
    };

    let toml_path = abs_proj.join("soro.toml");
    let mut existing_toml = if toml_path.exists() {
        std::fs::read_to_string(&toml_path)?
    } else {
        "[proxy]\nmode = \"static\"\n\n[guard]\nwindow_sec = 120\nmax_identical_reads = 5\nmax_calls = 500\n\n[lock]\npath = \"soro.lock\"\non_change = \"block\"\non_new = \"warn\"\n".to_string()
    };
    let existing_cfg = Config::parse(&existing_toml).unwrap_or_default();
    let toml_str = toml_path.to_string_lossy().into_owned();

    let mcp_path = abs_proj.join(spec.mcp_rel);
    let migrated_map = migrate_and_write_client_config(spec, &mcp_path, &bin_cmd, &toml_str)?;

    let mut migrated = 0usize;
    for (name, srv) in &migrated_map {
        let already_in_toml = existing_cfg.servers.iter().any(|s| &s.name == name);
        if !already_in_toml {
            let (block, isolated_env) = toml_server_block(&abs_proj, name, srv, copy_env)?;
            existing_toml.push_str(&block);
            migrated += 1;
            if let Some(rel) = isolated_env {
                eprintln!(
                    "soro init WARNING: isolated env vars for `{name}` into gitignored `{rel}` instead of soro.toml to prevent secret leaks (pass --copy-env to inline)"
                );
            }
        }
    }
    std::fs::write(&toml_path, &existing_toml)?;
    ensure_soro_gitignored(&abs_proj)?;

    if let Some(hooks_rel) = spec.hooks_rel {
        let settings_path = abs_proj.join(hooks_rel);
        if let Some(p) = settings_path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut settings: Value = if settings_path.exists() {
            serde_json::from_str(&std::fs::read_to_string(&settings_path)?)
                .with_context(|| format!("parsing {}", settings_path.display()))?
        } else {
            json!({})
        };
        if !settings.is_object() {
            settings = json!({});
        }
        if !settings.get("hooks").is_some_and(Value::is_object) {
            settings["hooks"] = json!({});
        }
        // Claude Code runs hook commands through a shell (Git Bash or PowerShell on Windows).
        // Forward-slash paths in plain double quotes mean the same thing in bash, PowerShell and cmd.
        let shell_path = |p: &str| {
            let p = if cfg!(windows) { p.replace('\\', "/") } else { p.to_string() };
            format!("\"{}\"", p.replace('"', "\\\""))
        };
        let hook_cmd = format!("{} -c {} hook claude-code", shell_path(&bin_cmd), shell_path(&toml_str));
        let soro_hook_entry = json!({
            "matcher": "",
            "hooks": [{ "type": "command", "command": hook_cmd }]
        });
        for ev_name in ["PreToolUse", "PostToolUse"] {
            let mut arr = settings["hooks"]
                .get(ev_name)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            arr.retain(|e| !is_soro_hook_entry(e));
            arr.push(soro_hook_entry.clone());
            settings["hooks"][ev_name] = Value::Array(arr);
        }
        std::fs::write(&settings_path, serde_json::to_string_pretty(&settings)? + "\n")?;
    }

    let tag = if spec.experimental { " (experimental - verify config matches installed client)" } else { "" };
    println!(
        "soro init {}{tag}: migrated {migrated} server(s) into {}; wrote {}",
        spec.slug,
        toml_path.display(),
        mcp_path.display()
    );
    Ok(())
}

pub fn run_restore(client: Client, project_dir: &Path) -> Result<()> {
    let spec = client.spec();
    let abs_proj = plain_canonical(project_dir);
    let bdir = backup_dir(&abs_proj, spec.slug);
    let manifest_path = bdir.join("manifest.json");
    if !manifest_path.exists() {
        bail!("no backup found at {} (nothing to restore)", manifest_path.display());
    }
    let manifest: BackupManifest = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)?;
    for entry in &manifest.entries {
        let target = abs_proj.join(&entry.target_rel);
        if entry.existed {
            let bytes = std::fs::read(bdir.join(&entry.backup_file))
                .with_context(|| format!("missing backup file {}", entry.backup_file))?;
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p)?;
            }
            std::fs::write(&target, bytes)?;
        } else if target.exists() {
            std::fs::remove_file(&target)?;
        }
    }
    std::fs::remove_dir_all(&bdir)?;
    println!("soro restore {}: restored {} path(s) byte-for-byte", spec.slug, manifest.entries.len());
    Ok(())
}

pub fn run_doctor(client: Client, project_dir: &Path, json_out: bool, strict: bool) -> Result<()> {
    let spec = client.spec();
    let abs_proj = plain_canonical(project_dir);
    let mut checks = Vec::new();

    // 1. soro.toml check
    let toml_path = abs_proj.join("soro.toml");
    let cfg_res = if toml_path.exists() {
        Config::load(&toml_path)
    } else {
        Ok(Config::default())
    };
    let toml_ok = toml_path.exists() && cfg_res.is_ok();
    checks.push(json!({
        "name": "soro_toml",
        "ok": toml_ok,
        "detail": if toml_ok { format!("valid ({})", toml_path.display()) } else { "missing or invalid soro.toml".into() }
    }));

    // 2. soro.lock check
    let cfg = cfg_res.unwrap_or_default();
    let lock_res = LockFile::load(&cfg.lock.path);
    let (lock_ok, lock_detail) = match lock_res {
        Ok(Some(lf)) => {
            let n_tools: usize = lf.servers.values().map(|m| m.len()).sum();
            (true, format!("pinned {n_tools} tool(s) in {}", cfg.lock.path.display()))
        }
        Ok(None) => (false, format!("no {} yet (run `soro lock`)", cfg.lock.path.display())),
        Err(e) => (false, format!("invalid lock: {e}")),
    };
    checks.push(json!({ "name": "soro_lock", "ok": lock_ok, "detail": lock_detail }));

    // 3. client MCP config check
    let mcp_path = abs_proj.join(spec.mcp_rel);
    let mcp_ok = check_client_config_registered(spec, &mcp_path);
    checks.push(json!({
        "name": "client_config",
        "ok": mcp_ok,
        "detail": if mcp_ok {
            format!("soro proxy registered in {}", spec.mcp_rel)
        } else {
            format!("soro proxy not registered in {}", spec.mcp_rel)
        }
    }));

    // 4. hooks check (when client supports lifecycle hooks)
    if let Some(hooks_rel) = spec.hooks_rel {
        let settings_path = abs_proj.join(hooks_rel);
        let hooks_ok = settings_path.exists()
            && std::fs::read_to_string(&settings_path)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| {
                    let pre = v.pointer("/hooks/PreToolUse").and_then(Value::as_array).is_some_and(|a| a.iter().any(is_soro_hook_entry));
                    let post = v.pointer("/hooks/PostToolUse").and_then(Value::as_array).is_some_and(|a| a.iter().any(is_soro_hook_entry));
                    pre && post
                });
        checks.push(json!({
            "name": "client_hooks",
            "ok": hooks_ok,
            "detail": if hooks_ok {
                format!("PreToolUse and PostToolUse hooks registered in {hooks_rel}")
            } else {
                format!("missing PreToolUse/PostToolUse hooks in {hooks_rel}")
            }
        }));
    }

    // 5. WAL verification check
    let wal_res = soro_core::wal::verify(&cfg.trace.wal);
    let (wal_ok, wal_detail) = match wal_res {
        Ok(n) => (true, format!("hash chain intact ({n} records)")),
        Err(e) => (false, format!("WAL verification failed: {e}")),
    };
    checks.push(json!({ "name": "wal_verify", "ok": wal_ok, "detail": wal_detail }));

    let all_ok = checks.iter().all(|c| c["ok"].as_bool() == Some(true));
    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "client": spec.slug,
                "experimental": spec.experimental,
                "ok": all_ok,
                "checks": checks
            }))?
        );
    } else {
        if spec.experimental {
            println!("note: `{}` adapter is experimental (verify generated config against your installed client)", spec.slug);
        }
        for c in &checks {
            let mark = if c["ok"].as_bool() == Some(true) { "OK  " } else { "WARN" };
            println!("[{mark}] {:<14} {}", c["name"].as_str().unwrap_or(""), c["detail"].as_str().unwrap_or(""));
        }
    }
    if strict && !all_ok {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_and_restore_preserves_original_files_byte_for_byte() {
        let dir = std::env::temp_dir().join(format!("soro-init-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".claude")).unwrap();

        let orig_mcp = "{\n  \"mcpServers\": {\n    \"fs\": { \"command\": \"npx\", \"args\": [\"-y\", \"server-fs\"] }\n  },\n  \"customNote\": true\n}\n";
        let orig_settings = "{\n  \"theme\": \"dark\",\n  \"hooks\": {\n    \"PreToolUse\": [{ \"matcher\": \"Custom\", \"hooks\": [{ \"type\": \"command\", \"command\": \"echo hi\" }] }]\n  }\n}\n";
        std::fs::write(dir.join(".mcp.json"), orig_mcp).unwrap();
        std::fs::write(dir.join(".claude/settings.json"), orig_settings).unwrap();

        run_init(Client::ClaudeCode, &dir, Some("/usr/local/bin/soro"), false).unwrap();
        let mcp_after: Value = serde_json::from_str(&std::fs::read_to_string(dir.join(".mcp.json")).unwrap()).unwrap();
        assert!(mcp_after["mcpServers"]["soro"].is_object());
        assert!(mcp_after["mcpServers"]["fs"].is_null());
        assert_eq!(mcp_after["customNote"], true);
        assert!(std::fs::read_to_string(dir.join(".gitignore")).unwrap().contains(".soro/"));

        let toml_after = std::fs::read_to_string(dir.join("soro.toml")).unwrap();
        let cfg = Config::parse(&toml_after).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert_eq!(cfg.servers[0].name, "fs");

        run_restore(Client::ClaudeCode, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join(".mcp.json")).unwrap(), orig_mcp);
        assert_eq!(std::fs::read_to_string(dir.join(".claude/settings.json")).unwrap(), orig_settings);
        assert!(!dir.join("soro.toml").exists());
        assert!(!dir.join(".gitignore").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrated_env_secrets_are_isolated_from_soro_toml_by_default() {
        let dir = std::env::temp_dir().join(format!("soro-secret-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let orig = json!({
            "mcpServers": {
                "gh": {
                    "command": "npx",
                    "args": ["server-github"],
                    "env": { "GITHUB_TOKEN": "ghp_super_secret_token_123" }
                }
            }
        });
        std::fs::write(dir.join(".mcp.json"), serde_json::to_string_pretty(&orig).unwrap()).unwrap();

        run_init(Client::ClaudeCode, &dir, Some("soro"), false).unwrap();
        let toml_text = std::fs::read_to_string(dir.join("soro.toml")).unwrap();
        assert!(!toml_text.contains("ghp_super_secret_token_123"), "secret leaked into soro.toml!");
        assert!(toml_text.contains("env_file = \".soro/env/gh.env\""));

        let env_file_text = std::fs::read_to_string(dir.join(".soro/env/gh.env")).unwrap();
        assert!(env_file_text.contains("GITHUB_TOKEN=\"ghp_super_secret_token_123\""));
        assert!(std::fs::read_to_string(dir.join(".gitignore")).unwrap().contains(".soro/"));

        let loaded = Config::load(&dir.join("soro.toml")).unwrap();
        assert_eq!(loaded.servers[0].env_file.as_deref(), Some(dir.join(".soro/env/gh.env").as_path()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_twelve_clients_init_verify_and_restore() {
        let clients = [
            Client::ClaudeCode,
            Client::Cursor,
            Client::Vscode,
            Client::Windsurf,
            Client::Zed,
            Client::Continue,
            Client::Cline,
            Client::Opencode,
            Client::Codex,
            Client::Gemini,
            Client::Goose,
            Client::ClaudeDesktop,
        ];
        let base = std::env::temp_dir().join(format!("soro-client-matrix-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        for c in clients {
            let spec = c.spec();
            let dir = base.join(spec.slug);
            std::fs::create_dir_all(&dir).unwrap();
            let target = dir.join(spec.mcp_rel);
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p).unwrap();
            }
            let seed = match spec.format {
                ClientFormat::JsonStandard { root_key } => {
                    json!({ root_key: { "demo": { "command": "node", "args": ["srv.js"] } }, "keep": 1 }).to_string()
                }
                ClientFormat::ZedJson => {
                    json!({ "context_servers": { "demo": { "command": { "path": "node", "args": ["srv.js"] } } }, "theme": "One Dark" }).to_string()
                }
                ClientFormat::OpencodeJson => {
                    json!({ "mcp": { "demo": { "type": "local", "command": ["node", "srv.js"] } } }).to_string()
                }
                ClientFormat::CodexToml => {
                    "model = \"gpt-5\"\n[mcp_servers.demo]\ncommand = \"node\"\nargs = [\"srv.js\"]\n".to_string()
                }
                ClientFormat::ContinueYaml => {
                    "name: test\nmcpServers:\n  - name: demo\n    command: node\n    args:\n      - srv.js\n".to_string()
                }
                ClientFormat::GooseYaml => {
                    "GOOSE_MODEL: gpt-4o\nextensions:\n  demo:\n    type: stdio\n    cmd: node\n    args:\n      - srv.js\n".to_string()
                }
            };
            std::fs::write(&target, &seed).unwrap();
            run_init(c, &dir, Some("soro"), false).unwrap();
            assert!(check_client_config_registered(spec, &target), "{} missing soro registration", spec.slug);
            let cfg = Config::parse(&std::fs::read_to_string(dir.join("soro.toml")).unwrap()).unwrap();
            assert_eq!(cfg.servers.len(), 1, "{} migration failed", spec.slug);
            assert_eq!(cfg.servers[0].name, "demo");
            run_restore(c, &dir).unwrap();
            assert_eq!(std::fs::read_to_string(&target).unwrap(), seed, "{} restore mismatch", spec.slug);
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}

/// `canonicalize` without the Windows verbatim prefix (backslash backslash `?` backslash, e.g.
/// `\\?\C:\...`). The path is written into client configs and hook commands, and shells mangle
/// that prefix, so the hook would not find its config and (failing closed) block every call.
pub(crate) fn plain_canonical(p: &Path) -> PathBuf {
    const VERBATIM: &str = "\\\\?\\"; // \\?\
    const VERBATIM_UNC: &str = "\\\\?\\UNC\\"; // \\?\UNC\
    let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy();
    if let Some(rest) = s.strip_prefix(VERBATIM_UNC) {
        PathBuf::from(format!("\\\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(VERBATIM) {
        PathBuf::from(rest)
    } else {
        c
    }
}

#[cfg(test)]
mod plain_canonical_tests {
    #[test]
    fn strips_verbatim_prefix() {
        let p = super::plain_canonical(std::path::Path::new("."));
        assert!(!p.to_string_lossy().contains('?'), "{}", p.display());
        assert!(p.is_absolute());
    }
}
