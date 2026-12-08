//! MCP over stdio, newline-delimited JSON-RPC 2.0.
//!
//! Hand-rolled on purpose for v0.3: the proxy only needs `initialize`, `tools/list`, `tools/call`,
//! `ping` and notifications, and passing JSON through untouched is safer than round-tripping it
//! through typed SDK structs that may drop fields. `rmcp` comes back in when we add Streamable HTTP.

pub mod proxy;
pub mod upstream;

pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// Separator between server and tool in the names the agent sees: `github__create_issue`.
pub const NS_SEP: &str = "__";

/// Longest tool name many host LLM APIs accept (`^[a-zA-Z0-9_-]{1,64}$`); one bad name can fail the whole turn.
pub const MAX_TOOL_NAME: usize = 64;

/// Name the agent sees for `tool` on `server`: `server__tool`. Characters outside `[A-Za-z0-9_-]` become
/// `_`; if anything was replaced, or the name is over 64 characters, a `_` plus 6 hex digits of a hash of
/// the original pair is appended (cutting the name to 57 first if needed). Deterministic across restarts,
/// so the prompt cache survives. The proxy keeps the exposed-name -> (server, tool) map; names are never
/// parsed back.
pub fn namespaced(server: &str, tool: &str) -> String {
    let raw = format!("{server}{NS_SEP}{tool}");
    let clean: String =
        raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if clean.len() <= MAX_TOOL_NAME && clean == raw {
        return clean;
    }
    let h = &soro_core::tool::sha256_hex(format!("{server}\u{0}{tool}").as_bytes())[..6];
    if clean.len() + 7 <= MAX_TOOL_NAME {
        return format!("{clean}_{h}");
    }
    format!("{}_{h}", &clean[..MAX_TOOL_NAME - 7])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(n: &str) -> bool {
        !n.is_empty() && n.len() <= MAX_TOOL_NAME && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    #[test]
    fn names_are_valid_unique_and_stable() {
        assert_eq!(namespaced("fs", "read_file"), "fs__read_file");
        let a = namespaced("my_company_jira_server", "search_issues_with_jql_pagination_and_filters");
        let b = namespaced("my_company_jira_server", "search_issues_with_jql_pagination_and_filtersX");
        assert!(valid(&a) && valid(&b) && a != b, "{a} {b}");
        assert_eq!(a, namespaced("my_company_jira_server", "search_issues_with_jql_pagination_and_filters"));
        let c = namespaced("web", "fetch.url");
        let d = namespaced("web", "fetch_url");
        assert!(valid(&c) && c != d, "{c} {d}");
    }
}
