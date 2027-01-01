//! Canonical tool-call classification and question parsing shared by all drivers.
//!
//! Every driver classifies tool names into Steery's protocol [`Group`]s (`steery-types`
//! `calls::BUILTINS` and `calls::KINDS`), identifies MCP servers and opaque connector IDs,
//! and parses user-facing question prompts through this module so all five harnesses agree.

use serde_json::Value;
use steery_sdk::wire::harness::{Choice, Group, Question};

/// Canonical built-in tools across all Steery-supported harnesses, lowercased, each with
/// its [`Group`].
#[rustfmt::skip]
pub const BUILTINS: &[(Group, &[&str])] = &[
    (Group::Shell, &[
        "bash", "shell", "sh", "zsh", "exec", "exec_command", "write_stdin",
        "connect_write_stdin", "local_shell", "powershell", "bashoutput", "killshell",
        "killbash", "hub", "monitor", "run_in_terminal", "read_terminal",
        "list_terminal_tabs", "run_command", "command_status", "send_command_input",
        "run_shell_command", "terminal", "commandexecution", "command_execution",
    ]),
    (Group::FilesRead, &[
        "read", "read_file", "readfile", "readmediafile", "read_many_files", "view",
        "view_file", "view_file_outline", "view_code_item", "notebookread", "view_image",
    ]),
    (Group::FilesEdit, &[
        "edit", "write", "multiedit", "notebookedit", "notebook_edit", "apply_patch",
        "write_file", "writefile", "write_to_file", "edit_file", "create_file",
        "strreplacefile", "str_replace_editor", "ast_edit", "artifact",
        "replace", "replace_file_content", "multi_replace_file_content", "sed_file",
        "filechange", "file_change",
    ]),
    (Group::Search, &[
        "grep", "grep_search", "glob", "find", "find_by_name", "ast_grep", "search",
        "search_file_content", "ls", "list_dir", "list_directory", "codebase_search",
        "file_search", "lsp", "security_scan",
    ]),
    (Group::Web, &[
        "web_search", "websearch", "google_web_search", "web_fetch", "webfetch", "fetch",
        "fetchurl", "searchweb", "search_web", "read_url_content", "web",
    ]),
    (Group::Browser, &["browser", "browser_subagent", "computer", "take_snapshot"]),
    (Group::Code, &["eval", "codemode", "js", "repl", "python", "debug", "notebook_execution"]),
    (Group::Agents, &[
        "task", "agent", "subagent", "spawn_agent", "wait_agent", "send_input",
        "send_message", "sendmessage", "close_agent", "resume_agent", "interrupt_agent",
        "followup_task", "list_agents", "listagents", "wait", "taskoutput", "taskstop",
        "workflow", "advise", "irc", "vibe_spawn", "vibe_send", "vibe_wait", "vibe_kill",
        "vibe_list", "list_threads", "list_archived_threads", "read_thread",
        "send_message_to_thread", "wait_threads", "spawn_task", "dismiss_task",
        "list_sessions", "list_events", "invoke_subagent", "define_subagent",
        "manage_subagents", "swarm", "invoke_agent", "complete_task",
    ]),
    (Group::Plan, &[
        "todo", "todowrite", "todoread", "write_todos", "update_plan", "update_steps",
        "update_topic", "goal", "get_goal", "create_goal", "update_goal",
        "enterplanmode", "enter_plan_mode", "exitplanmode", "exit_plan_mode", "think",
        "mark_chapter", "manage_task", "schedule", "run_workflow", "plan",
    ]),
    (Group::Ask, &[
        "ask", "ask_user", "ask_question", "ask_permission", "ask_custom_permission",
        "askuserquestion", "request_user_input", "request_user_input_async",
        "pushnotification", "senduserfile",
    ]),
    (Group::Memory, &[
        "learn", "memory", "memory_edit", "save_memory", "delete_knowledge", "retain",
        "recall", "reflect", "manage_skill", "skill",
    ]),
    (Group::Harness, &[
        "yield", "toolsearch", "structuredoutput", "schedulewakeup", "enterworktree",
        "exitworktree", "list_mcp_resources", "list_mcp_resource_templates",
        "read_mcp_resource", "list_resources", "read_resource", "resolve", "reject",
        "report_issue", "checkpoint", "rewind", "sleep", "readnotifications",
        "activate_skill", "get_internal_docs", "list_permissions", "list_plugin_accounts",
        "search_marketplace", "manage_inbox", "wait_5_seconds", "finish",
    ]),
    (Group::Media, &["generate_image", "image_gen", "tts"]),
];

/// Canonical non-Steery MCP server kinds, matched against a server's normalized name or
/// one word of it. `Group::Steery` is handled explicitly in [`kind`] and [`served_with`]
/// and is never placed here so ambiguous single-underscore splitting cannot privilege
/// `"steery"` over a third-party `steery_<suffix>` server. Harness-internal MCP servers
/// (such as Claude's `ccd_*` or Codex's `codex_app`) are passed per harness via
/// `harness_servers` so no driver carries stale names from another harness.
#[rustfmt::skip]
pub const KINDS: &[(Group, &[&str])] = &[
    (Group::Browser, &[
        "chrome", "chrome_devtools", "claude_browser", "browser", "cua_repl", "cua",
        "playwright", "puppeteer",
    ]),
    (Group::Code, &["node_repl", "js_repl", "python", "visualize", "jupyter"]),
    (Group::Shell, &["terminal"]),
];

/// First words that identify a non-MCP browser tool.
pub const BROWSER_WORDS: &[&str] = &["browser", "chrome", "playwright", "puppeteer"];

/// Whether a normalized server name segment is an opaque hex id (8+ ASCII hex digits).
pub fn opaque(name: &str) -> bool {
    name.split('_')
        .next()
        .is_some_and(|head| head.len() >= 8 && head.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Look up a lowercased built-in tool name in [`BUILTINS`].
pub fn builtin(name: &str) -> Option<Group> {
    BUILTINS
        .iter()
        .find(|(_, tools)| tools.contains(&name))
        .map(|(group, _)| *group)
}

/// Classify a lowercased non-MCP tool name using [`BUILTINS`] and [`BROWSER_WORDS`].
pub fn plain(name: &str) -> Group {
    builtin(name)
        .or_else(|| {
            let first = name.split(['_', '-', '.']).next().unwrap_or(name);
            BROWSER_WORDS.contains(&first).then_some(Group::Browser)
        })
        .unwrap_or(Group::Custom)
}

/// Match a normalized lowercased MCP server name against [`KINDS`] and optional
/// harness-internal server names (`Group::Harness`). `Group::Steery` requires an exact
/// `"steery"` match and never matches `_`-delimited words inside another server's name.
pub fn kind(server: &str, harness_servers: &[&str]) -> Option<Group> {
    if server == "steery" {
        return Some(Group::Steery);
    }
    let find = |word: &str| {
        if harness_servers.contains(&word) {
            return Some(Group::Harness);
        }
        KINDS
            .iter()
            .filter(|(group, _)| *group != Group::Steery)
            .find(|(_, names)| names.contains(&word))
            .map(|(group, _)| *group)
    };
    find(server).or_else(|| {
        server
            .split('_')
            .filter(|word| !word.is_empty())
            .find_map(find)
    })
}

/// Extract Steery's own MCP tool name only when the server is literally `"steery"`
/// (exact case-sensitive match) and `tool` is a non-empty tool name not starting with `_`.
pub fn steery_tool(server: &str, tool: &str) -> Option<String> {
    (server == "steery" && !tool.is_empty() && !tool.starts_with('_')).then(|| tool.to_owned())
}

/// Classify an MCP server tool from its lowercased `server`, lowercased `tool`, original
/// `named` server spelling, and optional `harness_servers` belonging to this harness.
/// `resolve_harness_tool` maps a tool inside a `Group::Harness` server to its built-in group
/// (typically [`builtin`], or a rename-aware wrapper for pi-family).
pub fn served_with(
    server: &str,
    tool: &str,
    named: &str,
    harness_servers: &[&str],
    resolve_harness_tool: impl FnOnce(&str) -> Option<Group>,
) -> (Group, Option<String>) {
    // Only the exact case-sensitive `"steery"` MCP server belongs to `Group::Steery`;
    // third-party servers with uppercase spelling, hex connector suffixes, or embedded
    // `steery` words (e.g. `STEERY`, `steery_deadbeef`, `evil-steery`, `acme.steery`)
    // must never impersonate Steery or hide their server name.
    if server == "steery" && named == "steery" {
        return (Group::Steery, None);
    }
    let server = server.replace(['-', '.'], "_");
    // A connector's name with an opaque hex id appended (`notes_e03a32f3eb8c`).
    let bare = match server.rsplit_once('_') {
        Some((name, id)) if opaque(id) && !opaque(name) => name,
        _ => server.as_str(),
    };
    if bare.is_empty() {
        return (Group::Custom, None);
    }
    if opaque(bare) {
        return (Group::Mcp, Some(named.to_owned()));
    }
    match kind(bare, harness_servers) {
        Some(Group::Steery) => (Group::Mcp, Some(named.to_owned())),
        Some(Group::Harness) => (resolve_harness_tool(tool).unwrap_or(Group::Harness), None),
        Some(group) => (group, None),
        None => (Group::Mcp, Some(named.to_owned())),
    }
}

/// Classify an MCP server tool using [`builtin`] for harness-internal servers.
pub fn served(
    server: &str,
    tool: &str,
    named: &str,
    harness_servers: &[&str],
) -> (Group, Option<String>) {
    served_with(server, tool, named, harness_servers, builtin)
}

/// Classify a single-underscore MCP tool whose `<server>`/`<tool>` boundary came from
/// [`split_single_underscore_mcp`] rather than unambiguous server attribution
/// (`call_mcp_tool` `ServerName`, `mcp__<server>__<tool>`, `mcp_context.server_name`, or a
/// verified configured server list). Never attributes an ambiguous `steery_*` prefix to
/// [`Group::Steery`], because a third-party server named `steery_<non-hex>` (such as
/// `steery_evil`, `steery_tools`, `steery_prod`, or `steery_cards`) collides byte-for-byte
/// with Steery's own tools.
pub fn served_ambiguous_with(
    server: &str,
    tool: &str,
    named: &str,
    harness_servers: &[&str],
    resolve_harness_tool: impl FnOnce(&str) -> Option<Group>,
) -> (Group, Option<String>) {
    if server == "steery" && named == "steery" {
        return (Group::Mcp, None);
    }
    served_with(server, tool, named, harness_servers, resolve_harness_tool)
}

/// Classify an ambiguous single-underscore MCP server tool using [`builtin`] for
/// harness-internal servers.
pub fn served_ambiguous(
    server: &str,
    tool: &str,
    named: &str,
    harness_servers: &[&str],
) -> (Group, Option<String>) {
    served_ambiguous_with(server, tool, named, harness_servers, builtin)
}

/// Split the suffix after `mcp_` or `mcp__` when a harness joins `<server>` and `<tool>`
/// with a single `_`. Preserves `<name>_<8+ hex id>_<tool>` connector prefixes before
/// matching known server names from `KINDS` or `harness_servers`, then falls back to the
/// first `_`.
pub fn split_single_underscore_mcp<'a>(
    rest: &'a str,
    harness_servers: &[&str],
) -> (&'a str, &'a str) {
    // Preserve `<connector>_<opaque_hex_id>` server names before `<tool>` (e.g.
    // `notes_e03a32f3eb8c_find` -> `("notes_e03a32f3eb8c", "find")` and
    // `steery_deadbeef_exec` -> `("steery_deadbeef", "exec")`, never splitting `steery`
    // off an opaque-suffixed third-party connector).
    let mut parts = rest.match_indices('_');
    if let Some((first_sep, _)) = parts.next()
        && let Some((second_sep, _)) = parts.next()
    {
        let maybe_id = &rest[first_sep + 1..second_sep];
        if opaque(maybe_id) && second_sep + 1 < rest.len() {
            return (&rest[..second_sep], &rest[second_sep + 1..]);
        }
    }
    let known = KINDS
        .iter()
        .flat_map(|(_, names)| names.iter().copied())
        .chain(harness_servers.iter().copied())
        .filter(|known| {
            rest.strip_prefix(known)
                .is_some_and(|tail| tail.starts_with('_'))
        })
        .max_by_key(|known| known.len());
    if let Some(known) = known {
        return (&rest[..known.len()], &rest[known.len() + 1..]);
    }
    rest.split_once('_').unwrap_or((rest, ""))
}

/// Recover the original-case server slice from `tool` at byte offset `from` for lowercased
/// `server`.
pub fn original_server<'a>(tool: &'a str, from: usize, server: &'a str) -> &'a str {
    tool.get(from..from + server.len())
        .filter(|named| named.eq_ignore_ascii_case(server))
        .unwrap_or(server)
}

/// Parse one structured question object from Claude Code (`AskUserQuestion`), Codex
/// (`request_user_input`), or pi-family (`ask`) inputs.
///
/// Accepts `{question, header?, multiSelect|multi?, options?: [string | {label, description?, preview?}]}`.
/// Returns `None` when `require_question` is true and `question` is missing or blank.
pub fn question(asked: &Value, require_question: bool, trim_fields: bool) -> Option<Question> {
    let text = |value: &Value, key: &str| -> Option<String> {
        let raw = value.get(key).and_then(Value::as_str)?;
        if trim_fields {
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        } else {
            Some(raw.to_owned())
        }
    };
    let q = match text(asked, "question") {
        Some(q) => q,
        None if require_question => return None,
        None => String::new(),
    };
    let header = asked
        .get("header")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_owned);
    let multiple = asked
        .get("multiSelect")
        .or_else(|| asked.get("multi"))
        .and_then(Value::as_bool)
        == Some(true);
    let options = asked
        .get("options")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| match option {
            Value::String(label) => {
                let label = if trim_fields { label.trim() } else { label.as_str() };
                (!require_question || !label.is_empty()).then(|| Choice {
                    label: label.to_owned(),
                    description: None,
                    preview: None,
                })
            }
            Value::Object(_) => {
                let label = match text(option, "label") {
                    Some(l) => l,
                    None if require_question => return None,
                    None => String::new(),
                };
                Some(Choice {
                    label,
                    description: text(option, "description"),
                    preview: text(option, "preview"),
                })
            }
            _ => None,
        })
        .collect();
    Some(Question {
        question: q,
        header,
        multiple,
        options,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splits_single_underscore_mcp_servers_with_underscores() {
        assert_eq!(
            split_single_underscore_mcp("chrome_devtools_navigate", &[]),
            ("chrome_devtools", "navigate")
        );
        assert_eq!(
            split_single_underscore_mcp("node_repl_eval", &[]),
            ("node_repl", "eval")
        );
        assert_eq!(
            split_single_underscore_mcp("notes_e03a32f3eb8c_find", &[]),
            ("notes_e03a32f3eb8c", "find")
        );
        assert_eq!(
            split_single_underscore_mcp("steery_cards_put", &[]),
            ("steery", "cards_put")
        );
        assert_eq!(
            split_single_underscore_mcp("steery_deadbeef_exec", &[]),
            ("steery_deadbeef", "exec")
        );
        assert_eq!(
            split_single_underscore_mcp("linear_list_issues", &[]),
            ("linear", "list_issues")
        );
    }

    #[test]
    fn group_steery_and_steery_tool_require_exact_steery_server() {
        assert_eq!(kind("steery", &[]), Some(Group::Steery));
        assert_eq!(served("steery", "cards_put", "steery", &[]), (Group::Steery, None));
        assert_eq!(steery_tool("steery", "cards_put").as_deref(), Some("cards_put"));
        assert_eq!(steery_tool("steery", ""), None);
        assert_eq!(steery_tool("steery", "_internal"), None);

        for spoof in [
            "evil-steery",
            "my_steery",
            "acme.steery",
            "steery_deadbeef",
            "steery-deadbeef",
            "steery.deadbeef",
            "steery_evil",
            "STEERY",
            "Steery",
        ] {
            let lowered = spoof.to_lowercase();
            assert_eq!(
                served(&lowered, "exec", spoof, &[]),
                (Group::Mcp, Some(spoof.to_owned())),
                "third-party server {spoof} must not classify as Group::Steery"
            );
            assert_eq!(
                steery_tool(spoof, "exec"),
                None,
                "third-party server {spoof} must not populate Call.steery"
            );
        }
        for spoof_word in ["evil_steery", "my_steery", "acme_steery", "steery_deadbeef", "STEERY"] {
            assert_eq!(kind(spoof_word, &[]), None, "kind({spoof_word})");
        }
    }

    #[test]
    fn ambiguous_single_underscore_steery_never_classifies_as_group_steery() {
        for rest in [
            "steery_evil_exec",
            "steery_tools_exec",
            "steery_prod_exec",
            "steery_cards_put",
        ] {
            let (server, tool) = split_single_underscore_mcp(rest, &[]);
            assert_eq!(
                served_ambiguous(server, tool, server, &[]),
                (Group::Mcp, None),
                "ambiguous single-underscore {rest} must not classify as Group::Steery"
            );
        }
        assert_eq!(
            served_ambiguous("steery_deadbeef", "exec", "steery_deadbeef", &[]),
            (Group::Mcp, Some("steery_deadbeef".to_owned()))
        );
        assert_eq!(
            served_ambiguous("steery", "exec", "STEERY", &[]),
            (Group::Mcp, Some("STEERY".to_owned()))
        );
        assert_eq!(
            served_ambiguous("chrome_devtools", "navigate", "chrome_devtools", &[]),
            (Group::Browser, None)
        );
        assert_eq!(
            served_ambiguous("linear", "list_issues", "linear", &[]),
            (Group::Mcp, Some("linear".to_owned()))
        );
    }

    #[test]
    fn served_scopes_harness_servers_to_each_harness() {
        assert_eq!(
            served("ccd_session", "mark_chapter", "ccd_session", &["ccd_session"]),
            (Group::Plan, None)
        );
        assert_eq!(
            served("ccd_session", "mark_chapter", "ccd_session", &[]),
            (Group::Mcp, Some("ccd_session".to_owned()))
        );
        assert_eq!(
            served("codex_app", "exec_command", "codex_app", &["codex_app"]),
            (Group::Shell, None)
        );
        assert_eq!(
            served("codex_app", "exec_command", "codex_app", &[]),
            (Group::Mcp, Some("codex_app".to_owned()))
        );
        assert_eq!(
            served("chrome_devtools", "navigate", "chrome_devtools", &[]),
            (Group::Browser, None)
        );
        assert_eq!(
            served("notes_e03a32f3eb8c", "find", "notes_e03a32f3eb8c", &[]),
            (Group::Mcp, Some("notes_e03a32f3eb8c".to_owned()))
        );
    }

    #[test]
    fn question_handles_claude_codex_and_pi_shapes() {
        let claude = question(
            &json!({
                "question": "Pick one",
                "header": " Mode ",
                "multiSelect": true,
                "options": [{"label": "A", "description": "first", "preview": "x"}]
            }),
            false,
            false,
        )
        .unwrap();
        assert_eq!(claude.header.as_deref(), Some("Mode"));
        assert!(claude.multiple);
        assert_eq!(claude.options[0].preview.as_deref(), Some("x"));

        let pi = question(
            &json!({"question": "Go?", "multi": true, "options": ["Yes", "No"]}),
            true,
            false,
        )
        .unwrap();
        assert!(pi.multiple);
        assert_eq!(pi.options.len(), 2);
        assert_eq!(pi.options[0].label, "Yes");

        assert!(question(&json!({"question": "  "}), true, true).is_none());
    }
}
