//! What a Codex tool call is: its tool as Steery spells it, its group, Steery's own tool
//! where it is one, and what a call that waits on the person puts to them.
//!
//! Codex files a tool an MCP server offers under the server (`"namespace":
//! "mcp__steery"`, `"name": "sessions_describe"`), where its hooks write
//! `mcp__steery__sessions_describe`. Its own namespaces (`multi_agent_v1`, `collaboration`,
//! `clock`) file its built-in tools and are no part of their names; its hooks glue them on
//! (`multi_agent_v1wait_agent`, `clock.sleep`). The groups are Steery's, read off a tool's
//! name alone, never its arguments.

use serde_json::Value;
use steery_driver_common::calls as shared;
use steery_sdk::wire::harness::{Asks, Call, Group, Question};

/// Codex's own namespaces.
const NAMESPACES: &[&str] = &["multi_agent_v1", "collaboration", "clock"];

/// MCP servers shipped for Codex's own app shell.
const HARNESS_SERVERS: &[&str] = &["codex_app"];

/// A call as the rollout files it: `name`, and `namespace` where an MCP server or Codex's
/// own family offers it.
pub fn spelled(name: &str, namespace: Option<&str>) -> String {
    match namespace {
        Some(server) if server.starts_with("mcp__") => format!("{server}__{name}"),
        _ => name.to_owned(),
    }
}

/// A tool as Codex's hooks name it, its own namespace dropped.
pub fn unglued(tool: &str) -> &str {
    for namespace in NAMESPACES {
        if let Some(rest) = tool.strip_prefix(namespace) {
            let rest = rest.strip_prefix('.').unwrap_or(rest);
            if !rest.is_empty() {
                return rest;
            }
        }
    }
    tool
}

/// One call: its id, its tool as Steery spells it, and its input as Codex wrote it. A
/// function's arguments are JSON text, read as the object they hold where they hold one.
pub fn call(id: &str, tool: &str, input: Value) -> Call {
    let input = match input {
        Value::String(text) => serde_json::from_str::<Value>(&text)
            .ok()
            .filter(Value::is_object)
            .unwrap_or(Value::String(text)),
        other => other,
    };
    let tool = unglued(tool).to_owned();
    let (group, server) = group(&tool);
    let steery = tool
        .strip_prefix("mcp__steery__")
        .and_then(|name| shared::steery_tool("steery", name));
    let asks = asks(&tool, &input);
    let edited_paths = shared::edited_paths(group, &input);
    Call {
        id: id.to_owned(),
        tool,
        input,
        group,
        server,
        steery,
        asks,
        parent: None,
        response: None,
        edited_paths,
    }
}

/// The group of a tool, and its MCP server where the group is `mcp`.
fn group(tool: &str) -> (Group, Option<String>) {
    let lowered = tool.to_lowercase();
    let Some(mut rest) = lowered.strip_prefix("mcp__") else {
        return (shared::plain(&lowered), None);
    };
    let mut from = "mcp__".len();
    while let Some(inner) = rest.strip_prefix("mcp__") {
        rest = inner;
        from += "mcp__".len();
    }
    // `mcp__<server>__<tool>`, a Codex server spelled `<server>.<family>` included.
    let (full_server, inner) = match rest.split_once("__") {
        Some((server, inner)) => (server, inner),
        None => rest.split_once('.').unwrap_or((rest, "")),
    };
    let named = shared::original_server(tool, from, full_server);
    let server = full_server.split('.').next().unwrap_or(full_server);
    shared::served(server, inner, named, HARNESS_SERVERS)
}

/// What a call puts to the person inside Codex, where it waits on them: `request_user_input`
/// (`{questions: [{id, header, question, options: [{label, description}]}]}`), and the two
/// question tools the hook document Codex shares with Claude Code names, `AskUserQuestion`
/// and `ExitPlanMode`.
fn asks(tool: &str, input: &Value) -> Option<Asks> {
    match tool.to_lowercase().as_str() {
        "exitplanmode" | "exit_plan_mode" => Some(Asks::Plan(
            input
                .get("plan")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )),
        "askuserquestion" | "request_user_input" | "request_user_input_async" => {
            let questions: Vec<Question> = input
                .get("questions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|asked| shared::question(asked, true, true))
                .collect();
            (!questions.is_empty()).then_some(Asks::Questions(questions))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn codex_tools_are_named_and_grouped_as_steery_reads_them() {
        let steery = call(
            "c1",
            &spelled("sessions_describe", Some("mcp__steery")),
            json!("{\"id\":\"r\"}"),
        );
        assert_eq!(steery.tool, "mcp__steery__sessions_describe");
        assert_eq!(steery.group, Group::Steery);
        assert_eq!(steery.steery.as_deref(), Some("sessions_describe"));
        assert_eq!(steery.input, json!({"id": "r"}));

        let shell = call(
            "c2",
            &spelled("exec_command", None),
            json!("{\"cmd\":\"ls\"}"),
        );
        assert_eq!(shell.group, Group::Shell);
        // Codex's hooks glue its own namespace onto a tool's name.
        assert_eq!(
            call("c3", "multi_agent_v1wait_agent", Value::Null).tool,
            "wait_agent"
        );
        assert_eq!(
            call("c3", "multi_agent_v1wait_agent", Value::Null).group,
            Group::Agents
        );
        assert_eq!(call("c4", "clock.sleep", Value::Null).group, Group::Harness);
        let theirs = call("c5", "mcp__notes__find", Value::Null);
        assert_eq!(
            (theirs.group, theirs.server.as_deref()),
            (Group::Mcp, Some("notes"))
        );
        assert_eq!(
            call("c6", "mcp__codex_apps__github_fetch", Value::Null).group,
            Group::Mcp
        );
        let patch = call(
            "c7",
            "apply_patch",
            json!("*** Begin Patch\n*** Update File: src/main.rs\n*** Add File: src/new.rs\n*** End Patch"),
        );
        assert_eq!(patch.group, Group::FilesEdit);
        assert_eq!(patch.edited_paths, vec!["src/main.rs", "src/new.rs"]);
        for (tool, expected_server) in [
            ("mcp__evil-steery__exec", "evil-steery"),
            ("mcp__my_steery__exec", "my_steery"),
            ("mcp__acme.steery__exec", "acme.steery"),
            ("mcp__steery.evil__exec", "steery.evil"),
            ("mcp__steery_deadbeef__exec", "steery_deadbeef"),
            ("mcp__STEERY__exec", "STEERY"),
        ] {
            let spoof = call("s", tool, Value::Null);
            assert_eq!(
                (spoof.group, spoof.server.as_deref(), spoof.steery.as_deref()),
                (Group::Mcp, Some(expected_server), None),
                "{tool}"
            );
        }
    }

    #[test]
    fn a_question_tool_says_what_it_asks() {
        let asked = call(
            "q",
            "request_user_input",
            json!({"questions": [
            {"id": "a", "header": "Scope", "question": "Which?", "options": [
                {"label": "One", "description": "the first"}, {"label": "Two"}]}]}),
        );
        let Some(Asks::Questions(questions)) = asked.asks else {
            panic!("asks")
        };
        assert_eq!(questions[0].header.as_deref(), Some("Scope"));
        assert_eq!(questions[0].options.len(), 2);
        assert_eq!(
            call("p", "ExitPlanMode", json!({"plan": "do it"})).asks,
            Some(Asks::Plan("do it".into()))
        );
    }
}
