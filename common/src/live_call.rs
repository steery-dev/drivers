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
        Some((byte, _)) => format!("{}…", &trimmed[..byte].trim_end()),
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
    if let Some(mut rest) = tool.strip_prefix("mcp__") {
        while let Some(inner) = rest.strip_prefix("mcp__") {
            rest = inner;
        }
        let server = if let Some((server, _)) = rest.split_once("__") {
            (!server.is_empty()).then(|| server.to_owned())
        } else if rest.eq_ignore_ascii_case("steery")
            || rest
                .get(..7)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("steery_"))
        {
            return (Some(Group::Steery), None);
        } else {
            let head = rest.split_once('_').map_or(rest, |(server, _)| server);
            (!head.is_empty()).then(|| head.to_owned())
        };
        if server
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("steery"))
        {
            return (Some(Group::Steery), None);
        }
        return (Some(Group::Mcp), server);
    }
    let lower = tool.to_ascii_lowercase();
    let group = match lower.as_str() {
        "bash" | "shell" | "sh" | "zsh" | "powershell" | "run_command" | "exec_command"
        | "local_shell" | "terminal" | "commandexecution" | "command_execution" => Group::Shell,
        "read" | "read_file" | "view_file" | "view_file_outline" | "view_code_item"
        | "list_dir" | "read_resource" | "list_resources" => Group::FilesRead,
        "edit" | "write" | "write_file" | "edit_file" | "multiedit" | "apply_patch"
        | "notebookedit" | "replace_file_content" | "multi_replace_file_content"
        | "write_to_file" | "filechange" | "file_change" => Group::FilesEdit,
        "grep" | "glob" | "find" | "grep_search" | "find_by_name" | "search" => Group::Search,
        "webfetch" | "websearch" | "search_web" | "read_url_content" | "web_search" => Group::Web,
        "browser" | "browser_subagent" | "playwright" => Group::Browser,
        "task" | "agent" | "spawn_agent" | "invoke_subagent" | "send_message"
        | "manage_subagents" | "subagent" => Group::Agents,
        "todowrite" | "update_steps" | "update_plan" | "plan" => Group::Plan,
        "askuserquestion" | "ask_question" => Group::Ask,
        _ if lower.contains("command") || lower.contains("shell") || lower.contains("bash") => {
            Group::Shell
        }
        _ if lower.contains("search") || lower.contains("grep") || lower.contains("glob") => {
            Group::Search
        }
        _ if lower.contains("edit") || lower.contains("write") || lower.contains("patch") => {
            Group::FilesEdit
        }
        _ if lower.contains("read") || lower.contains("view") || lower.contains("list") => {
            Group::FilesRead
        }
        _ if lower.contains("web") || lower.contains("fetch") || lower.contains("http") => {
            Group::Web
        }
        _ if lower.contains("mcp") => Group::Mcp,
        _ => return (None, None),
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
        assert_eq!(
            classify_tool("mcp__steery_cards_put"),
            (Some(Group::Steery), None)
        );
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
