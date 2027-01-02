//! What a Claude Code tool call is: its group, Steery's own tool where it is one, and what
//! it puts to the person where it waits on them.
//!
//! The groups are Steery's (`steery-types` `calls::tool_group`), read off a tool's name
//! alone, never its arguments: Claude Code's own tools by name, and an MCP tool, which
//! Claude Code always spells `mcp__<server>__<tool>`, by its server.

use serde_json::Value;
use steery_driver_common::calls as shared;
use steery_sdk::wire::harness::{Asks, Call, Group};

use crate::STEERY;

/// MCP servers shipped for Claude Code's own app shell (`ccd_*`).
const HARNESS_SERVERS: &[&str] = &["ccd_session", "ccd_session_mgmt", "ccd_view", "ccd_host"];

/// One call as Claude Code names it: a `tool_use` block's `id`, `name` and `input` in a
/// transcript, or a hook document's `tool_use_id`, `tool_name` and `tool_input`. Its
/// `parent` and `response` are the caller's to set.
pub fn call(id: &str, tool: &str, input: Value) -> Call {
    let (group, server) = group(tool);
    let steery = tool
        .strip_prefix("mcp__")
        .and_then(|rest| rest.strip_prefix(STEERY))
        .and_then(|rest| rest.strip_prefix("__"))
        .and_then(|name| shared::steery_tool(STEERY, name));
    let asks = asks(tool, &input);
    let edited_paths = shared::edited_paths(group, &input);
    Call {
        id: id.to_owned(),
        tool: tool.to_owned(),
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

/// What a call waits on the person for: `AskUserQuestion`, a form of up to four questions
/// with their options, and `ExitPlanMode`, a plan waiting for a yes. A plan the call
/// carries none of is still a plan waiting, as the runtime's card says it.
fn asks(tool: &str, input: &Value) -> Option<Asks> {
    match tool {
        "AskUserQuestion" => Some(Asks::Questions(
            input
                .get("questions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|asked| shared::question(asked, false, false))
                .collect(),
        )),
        "ExitPlanMode" => Some(Asks::Plan(
            input
                .get("plan")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        )),
        _ => None,
    }
}

/// The group of a tool, and its MCP server as Claude Code spells it where the group is
/// `mcp`.
fn group(tool: &str) -> (Group, Option<String>) {
    let lowered = tool.to_lowercase();
    let Some(rest) = lowered.strip_prefix("mcp__") else {
        return (shared::plain(&lowered), None);
    };
    let (server, inner) = rest.split_once("__").unwrap_or((rest, ""));
    let named = shared::original_server(tool, "mcp__".len(), server);
    shared::served(server, inner, named, HARNESS_SERVERS)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use steery_sdk::wire::harness::{Choice, Question};

    use super::*;

    /// Claude Code's own tools by their names, an MCP tool by its server, and Steery's own
    /// by the tool it is.
    #[test]
    fn a_call_is_grouped_by_its_tool_alone() {
        let grouped = |tool: &str| {
            let call = call("t", tool, Value::Null);
            (call.group, call.server, call.steery)
        };
        for (tool, group) in [
            ("Bash", Group::Shell),
            ("Read", Group::FilesRead),
            ("Edit", Group::FilesEdit),
            ("Write", Group::FilesEdit),
            ("MultiEdit", Group::FilesEdit),
            ("NotebookEdit", Group::FilesEdit),
            ("Grep", Group::Search),
            ("Glob", Group::Search),
            ("WebFetch", Group::Web),
            ("WebSearch", Group::Web),
            ("Task", Group::Agents),
            ("Agent", Group::Agents),
            ("TodoWrite", Group::Plan),
            ("ExitPlanMode", Group::Plan),
            ("AskUserQuestion", Group::Ask),
            ("Skill", Group::Memory),
            ("browser_new_tab", Group::Browser),
            ("my_own_tool", Group::Custom),
        ] {
            assert_eq!(grouped(tool), (group, None, None), "{tool}");
        }
        assert_eq!(
            grouped("mcp__steery__requests_create"),
            (Group::Steery, None, Some("requests_create".to_owned()))
        );
        for (tool, expected_server) in [
            ("mcp__evil-steery__exec", "evil-steery"),
            ("mcp__my_steery__exec", "my_steery"),
            ("mcp__acme.steery__exec", "acme.steery"),
            ("mcp__steery_deadbeef__exec", "steery_deadbeef"),
            ("mcp__STEERY__exec", "STEERY"),
        ] {
            assert_eq!(
                grouped(tool),
                (Group::Mcp, Some(expected_server.to_owned()), None),
                "{tool}"
            );
        }
        assert_eq!(grouped("mcp__steery___evil"), (Group::Steery, None, None));
        assert_eq!(
            grouped("mcp__claude-in-chrome__navigate"),
            (Group::Browser, None, None)
        );
        assert_eq!(
            grouped("mcp__ccd_session__mark_chapter"),
            (Group::Plan, None, None),
            "a tool the app ships for itself, by the tool where it is known"
        );
        assert_eq!(
            grouped("mcp__Linear__list_issues"),
            (Group::Mcp, Some("Linear".to_owned()), None)
        );
        assert_eq!(
            grouped("mcp__notes_e03a32f3eb8c__find"),
            (Group::Mcp, Some("notes_e03a32f3eb8c".to_owned()), None),
            "a connector's appended id is no part of its kind"
        );
    }

    /// `AskUserQuestion` puts its questions to the person, and `ExitPlanMode` its plan.
    #[test]
    fn a_question_or_a_plan_waits_on_the_person() {
        let asked = call(
            "t1",
            "AskUserQuestion",
            json!({"questions": [
                {"question": "Which store?", "header": " Storage ", "multiSelect": false,
                 "options": [{"label": "Postgres", "description": "one node"},
                             {"label": "Split", "preview": "| a | b |"}]},
                {"question": "Which regions?", "multiSelect": true, "options": []}]}),
        );
        assert_eq!(
            asked.asks,
            Some(Asks::Questions(vec![
                Question {
                    question: "Which store?".into(),
                    header: Some("Storage".into()),
                    multiple: false,
                    options: vec![
                        Choice {
                            label: "Postgres".into(),
                            description: Some("one node".into()),
                            preview: None,
                        },
                        Choice {
                            label: "Split".into(),
                            description: None,
                            preview: Some("| a | b |".into()),
                        },
                    ],
                },
                Question {
                    question: "Which regions?".into(),
                    header: None,
                    multiple: true,
                    options: Vec::new(),
                },
            ]))
        );
        assert_eq!(
            call("t2", "ExitPlanMode", json!({"plan": "## Step one"})).asks,
            Some(Asks::Plan("## Step one".into()))
        );
        assert_eq!(
            call("t3", "ExitPlanMode", json!({})).asks,
            Some(Asks::Plan(String::new()))
        );
        assert_eq!(call("t4", "Bash", json!({"command": "ls"})).asks, None);
        assert_eq!(
            call("t5", "Edit", json!({"file_path": "/repo/src/a.rs"})).edited_paths,
            vec!["/repo/src/a.rs"]
        );
        assert_eq!(
            call("t6", "NotebookEdit", json!({"notebook_path": "/repo/nb.ipynb"})).edited_paths,
            vec!["/repo/nb.ipynb"]
        );
        assert!(call("t7", "Read", json!({"file_path": "/repo/src/a.rs"})).edited_paths.is_empty());
    }
}
