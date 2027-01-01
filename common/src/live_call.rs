//! Shared rich running tool-call metadata extractors (`LiveCall` protocol 28): extracts
//! concise `detail` (command, path, query, URL, or target), one-line `about` (description,
//! intent, or ACP title), tail-bounded live `output`, and fallback tool `Group` classification
//! across all Rust drivers.

use serde_json::Value;
use steery_sdk::wire::harness::Group;

/// Maximum Unicode scalar characters for `LiveCall.detail`.
pub const DETAIL_MAX: usize = 4_000;
/// Maximum Unicode scalar characters for `LiveCall.about`.
pub const ABOUT_MAX: usize = 120;
/// Maximum UTF-8 bytes kept in `LiveCall.output` (newest tail).
pub const OUTPUT_MAX: usize = 2_000;

/// Truncate `text` to at most `max_chars` Unicode scalars, appending `"…"` when cut.
pub fn cap_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((byte, _)) => format!("{}…", trimmed[..byte].trim_end()),
        None => trimmed.to_owned(),
    }
}

/// Collapse `text` onto a single trimmed line capped at `max_chars` characters.
pub fn one_line(text: &str, max_chars: usize) -> Option<String> {
    let flat = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if flat.is_empty() {
        return None;
    }
    Some(cap_chars(&flat, max_chars))
}

/// Keep the newest [`OUTPUT_MAX`] bytes of `combined` on a valid UTF-8 boundary so live
/// streaming tool output stays bounded while always displaying the latest progress.
pub fn append_output_tail(existing: Option<&str>, delta: &str) -> Option<String> {
    let mut combined = String::with_capacity(
        existing.map_or(0, str::len).saturating_add(delta.len()),
    );
    if let Some(prev) = existing {
        combined.push_str(prev);
    }
    combined.push_str(delta);
    bound_output_tail(&combined)
}

/// Bound a full or incremental output string to its newest [`OUTPUT_MAX`] bytes.
pub fn bound_output_tail(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return None;
    }
    if trimmed.len() <= OUTPUT_MAX {
        return Some(trimmed.to_owned());
    }
    let mut start = trimmed.len() - OUTPUT_MAX;
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    let slice = &trimmed[start..];
    // Prefer starting on a fresh line when a newline exists near the cut.
    let aligned = slice
        .find('\n')
        .filter(|&at| at + 1 < slice.len() && at < 160)
        .map_or(slice, |at| &slice[at + 1..]);
    let clean = aligned.trim_start_matches('\r');
    (!clean.trim().is_empty()).then(|| clean.to_owned())
}

fn str_field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let obj = value.as_object()?;
    for key in keys {
        if let Some(text) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed);
            }
        }
    }
    None
}

/// Extract a concise command, path, query, URL, or target summary from structured tool input.
pub fn extract_detail(tool: &str, input: &Value) -> Option<String> {
    if let Some(text) = input.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| cap_chars(trimmed, DETAIL_MAX));
    }
    // Check nested command/input object for MCP or wrapper calls (`Arguments`, `args`, `input`).
    if let Some(nested) = input
        .get("Arguments")
        .or_else(|| input.get("arguments"))
        .or_else(|| input.get("args"))
        .filter(|v| v.is_object())
        && let Some(detail) = extract_detail(tool, nested)
    {
        return Some(detail);
    }
    // Command arrays (`["git", "status"]`).
    if let Some(cmd) = input
        .get("command")
        .or_else(|| input.get("cmd"))
        .and_then(Value::as_array)
    {
        let joined: Vec<&str> = cmd.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            return Some(cap_chars(&joined.join(" "), DETAIL_MAX));
        }
    }
    // Shell commands first.
    if let Some(cmd) = str_field(
        input,
        &[
            "CommandLine",
            "command",
            "cmd",
            "script",
            "code",
            "raw_command",
        ],
    ) {
        return Some(cap_chars(cmd, DETAIL_MAX));
    }
    // File paths and targets.
    if let Some(path) = str_field(
        input,
        &[
            "Path",
            "file_path",
            "path",
            "TargetFile",
            "AbsolutePath",
            "notebook_path",
            "DirectoryPath",
            "SearchPath",
            "directory",
            "dir",
            "file",
        ],
    ) {
        if let Some(pattern) = str_field(input, &["pattern", "Query", "query", "regex"]) {
            return Some(cap_chars(&format!("{pattern} in {path}"), DETAIL_MAX));
        }
        return Some(cap_chars(path, DETAIL_MAX));
    }
    // Search queries, URLs, prompts, and targets.
    if let Some(target) = str_field(
        input,
        &[
            "query",
            "Query",
            "pattern",
            "regex",
            "url",
            "Url",
            "TargetUrl",
            "uri",
            "Uri",
            "address",
            "Address",
            "subject",
            "Subject",
            "prompt",
            "Prompt",
            "task",
            "Task",
            "message",
            "Message",
            "target",
            "Target",
            "title",
            "Title",
        ],
    ) {
        return Some(cap_chars(target, DETAIL_MAX));
    }
    // MCP tool name when `ServerName`/`ToolName` appear in Antigravity `call_mcp_tool`.
    if let (Some(server), Some(name)) = (
        str_field(input, &["ServerName", "server"]),
        str_field(input, &["ToolName", "tool"]),
    ) {
        return Some(cap_chars(&format!("{server}.{name}"), DETAIL_MAX));
    }
    // Fallback: first short informative string property in object.
    if let Some(obj) = input.as_object() {
        for (k, v) in obj {
            if matches!(
                k.as_str(),
                "toolSummary" | "description" | "intent" | "WaitMsBeforeAsync" | "wait" | "id"
            ) {
                continue;
            }
            if let Some(s) = v.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(tool) {
                    return Some(cap_chars(trimmed, DETAIL_MAX));
                }
            }
        }
    }
    None
}

/// Extract a concise one-line purpose/intent (`about`) for a running tool call.
pub fn extract_about(
    tool: &str,
    input: &Value,
    title: Option<&str>,
    detail: Option<&str>,
) -> Option<String> {
    let candidate = title
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(tool))
        .or_else(|| {
            str_field(
                input,
                &[
                    "toolSummary",
                    "intent",
                    "description",
                    "summary",
                    "purpose",
                    "label",
                    "Role",
                ],
            )
        })?;
    let flat = one_line(candidate, ABOUT_MAX)?;
    if detail.is_some_and(|d| d.trim() == flat) {
        return None;
    }
    Some(flat)
}

/// Fallback tool classification into protocol `Group` and optional MCP server name.
pub fn classify_tool(tool: &str) -> (Option<Group>, Option<String>) {
    let lower = tool.to_ascii_lowercase();
    if let Some(mut rest) = lower.strip_prefix("mcp__") {
        let mut from = "mcp__".len();
        while let Some(inner) = rest.strip_prefix("mcp__") {
            rest = inner;
            from += "mcp__".len();
        }
        let (group, server) = match rest.split_once("__") {
            Some((server, inner)) => {
                if server.is_empty() {
                    return (Some(Group::Mcp), None);
                }
                let named = crate::calls::original_server(tool, from, server);
                crate::calls::served(server, inner, named, &[])
            }
            None => {
                let (server, inner) = crate::calls::split_single_underscore_mcp(rest, &[]);
                if server.is_empty() {
                    return (Some(Group::Mcp), None);
                }
                let named = crate::calls::original_server(tool, from, server);
                crate::calls::served_ambiguous(server, inner, named, &[])
            }
        };
        return (Some(group), server);
    }
    if let Some(group) = crate::calls::builtin(&lower) {
        return (Some(group), None);
    }
    let first = lower.split(['_', '-', '.']).next().unwrap_or(&lower);
    if crate::calls::BROWSER_WORDS.contains(&first) {
        return (Some(Group::Browser), None);
    }
    let group = if lower.contains("command") || lower.contains("shell") || lower.contains("bash") {
        Group::Shell
    } else if lower.contains("search") || lower.contains("grep") || lower.contains("glob") {
        Group::Search
    } else if lower.contains("edit") || lower.contains("write") || lower.contains("patch") {
        Group::FilesEdit
    } else if lower.contains("read") || lower.contains("view") || lower.contains("list") {
        Group::FilesRead
    } else if lower.contains("web") || lower.contains("fetch") || lower.contains("http") {
        Group::Web
    } else if lower.contains("mcp") {
        Group::Mcp
    } else {
        return (None, None);
    };
    (Some(group), None)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn extracts_detail_and_about_for_common_tools() {
        let input = json!({
            "CommandLine": "cargo test -p acp-family",
            "toolSummary": "Run ACP unit tests"
        });
        let detail = extract_detail("run_command", &input);
        assert_eq!(detail.as_deref(), Some("cargo test -p acp-family"));
        let about = extract_about("run_command", &input, None, detail.as_deref());
        assert_eq!(about.as_deref(), Some("Run ACP unit tests"));

        let claude_bash = json!({
            "command": "git status -sb",
            "description": "Check git status"
        });
        let d2 = extract_detail("Bash", &claude_bash);
        assert_eq!(d2.as_deref(), Some("git status -sb"));
        assert_eq!(
            extract_about("Bash", &claude_bash, None, d2.as_deref()).as_deref(),
            Some("Check git status")
        );

        let mcp = json!({
            "ServerName": "steery",
            "ToolName": "cards_put",
            "Arguments": {"title": "Deploy release"}
        });
        assert_eq!(
            extract_detail("call_mcp_tool", &mcp).as_deref(),
            Some("Deploy release")
        );
    }

    #[test]
    fn bounds_output_tail_cleanly_on_utf8_and_newlines() {
        let prefix = "line\n".repeat(600);
        let tail = append_output_tail(Some(&prefix), "test door::wake ... ok\n").unwrap();
        assert!(tail.len() <= OUTPUT_MAX);
        assert!(tail.ends_with("test door::wake ... ok"));
    }

    #[test]
    fn classifies_mcp_and_shell_tools() {
        assert_eq!(
            classify_tool("mcp__github__create_pr"),
            (Some(Group::Mcp), Some("github".into()))
        );
        assert_eq!(
            classify_tool("mcp__steery__cards_put"),
            (Some(Group::Steery), None)
        );
        for ambiguous in [
            "mcp__steery_evil_exec",
            "mcp__steery_tools_exec",
            "mcp__steery_prod_exec",
            "mcp__steery_cards_put",
        ] {
            assert_eq!(
                classify_tool(ambiguous),
                (Some(Group::Mcp), None),
                "{ambiguous}"
            );
        }
        for (tool, expected_server) in [
            ("mcp__evil-steery__exec", "evil-steery"),
            ("mcp__my_steery__exec", "my_steery"),
            ("mcp__acme.steery__exec", "acme.steery"),
            ("mcp__steery_deadbeef__exec", "steery_deadbeef"),
            ("mcp__steery_deadbeef_exec", "steery_deadbeef"),
            ("mcp__STEERY__exec", "STEERY"),
        ] {
            assert_eq!(
                classify_tool(tool),
                (Some(Group::Mcp), Some(expected_server.into())),
                "{tool}"
            );
        }
        assert_eq!(
            classify_tool("mcp__github_create_pr"),
            (Some(Group::Mcp), Some("github".into()))
        );
        assert_eq!(
            classify_tool("mcp__my_server__do_work"),
            (Some(Group::Mcp), Some("my_server".into()))
        );
        assert_eq!(classify_tool("run_command"), (Some(Group::Shell), None));
    }
}
