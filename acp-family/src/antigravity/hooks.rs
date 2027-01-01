//! Antigravity's hooks: which of its moments Steery reads, what a moment's document says
//! (`hook/read`), and how Steery's answer is printed back for Antigravity to parse
//! (`hook/answer`). Antigravity runs each hook as a shell command with one JSON document on
//! standard input, its keys in camel case: `conversationId`, `workspacePaths`, `cwd`,
//! `transcriptPath`, `artifactDirectoryPath`, `modelName`, `lastUserInput`, then the
//! event's own (`toolCall`, `stepIdx`, `error`, `invocationNum`, `terminationReason`,
//! `fullyIdle`). It reads the hook's standard output as JSON (the hooks page of its docs).
//!
//! Four things the documents do not say. A document carries no time. A call has no id of
//! its own: `stepIdx` is the step that will hold its result, the id the transcript's reader
//! gives it. A sub-agent's hooks fire with its own conversation's id, and at its first
//! moment the database does not yet name its lead; the lead's
//! `brain/<lead>/.system_generated/subagents/<its id>.json` does, so the moment is read as
//! the lead's. And a lead that started a sub-agent fires `Stop` with `fullyIdle` false
//! when its own loop pauses; the sub-agent's result wakes it, and it stops again idle.

use std::io::{BufRead as _, BufReader};
use std::path::PathBuf;

use super::store::Store;
use crate::turn::hooks as turn_hooks;
use serde_json::{Value, json};
use steery_sdk::Error;
use steery_sdk::wire::harness::{
    Answer, Decision, Hook, HookAnswer, HookAnswered, HookKind, HookMoment, HookRead, Model,
    Moment, Says, TurnState, Via,
};

/// How long Antigravity gives a hook that only says a moment happened: its own default.
const SAYS_WAITS: u32 = 30;
/// How long Antigravity gives a hook that may put the call to a person, who answers from a
/// phone; the runtime answers within `waits - 90`. A day.
const ASKS_WAITS: u32 = 86_400;

/// One of Antigravity's hook events Steery is hooked on, by its name in `hooks.json`.
pub(crate) struct Event {
    pub(crate) name: &'static str,
    kind: HookKind,
    says: &'static [Says],
    /// The seconds setup gives its hook, as `hooks.json`'s `timeout`.
    pub(crate) waits: u32,
    /// Whether `hooks.json` lists its hooks under a `matcher`, as it does a tool's.
    pub(crate) matched: bool,
}

/// Every event Antigravity fires once per moment that Steery reads, in the order setup
/// writes them. Antigravity puts a hook's `injectSteps` in the conversation at
/// `SessionStart` and `PreInvocation`, and goes on from a `Stop` that a hook answers
/// `continue`. `PreInvocation` fires before every model call; the first on a prompt is the
/// prompt's moment. `PostInvocation` says nothing the transcript does not.
pub(crate) const EVENTS: [Event; 5] = [
    Event {
        name: "SessionStart",
        kind: HookKind::SessionStart,
        says: &[Says::Context],
        waits: SAYS_WAITS,
        matched: false,
    },
    Event {
        name: "PreInvocation",
        kind: HookKind::Prompt,
        says: &[Says::Context],
        waits: SAYS_WAITS,
        matched: false,
    },
    // Antigravity reads no paragraph before a call: only a decision.
    Event {
        name: "PreToolUse",
        kind: HookKind::BeforeCall,
        says: &[],
        waits: ASKS_WAITS,
        matched: true,
    },
    // Antigravity reads nothing back after a call.
    Event {
        name: "PostToolUse",
        kind: HookKind::AfterCall,
        says: &[],
        waits: SAYS_WAITS,
        matched: true,
    },
    Event {
        name: "Stop",
        kind: HookKind::TurnEnd,
        says: &[Says::Context],
        waits: SAYS_WAITS,
        matched: false,
    },
];

/// The hooks `initialize` declares.
pub fn table() -> Vec<Hook> {
    EVENTS
        .iter()
        .map(|event| Hook {
            event: event.name.to_owned(),
            kind: event.kind,
            via: Via::Command,
            says: event.says.to_vec(),
            waits: Some(event.waits),
            // Antigravity hands a hook no file to export a lead into.
            env: Vec::new(),
            room: None,
            // It keeps no permission from a hook.
            keeps: (event.kind == HookKind::BeforeCall).then(Vec::new),
        })
        .collect()
}

/// The moment a hook's document says, or none for an event Steery is not hooked on, a
/// document that names no conversation, a model call within a turn, or a lead that paused
/// for its sub-agents. Its model is said as Antigravity's models last listed it (`listed`,
/// [`super::models::said`]).
pub fn read(store: &Store, listed: &[Model], read: HookRead) -> Result<HookMoment, Error> {
    let document = parse(&read.document)?;
    Ok(HookMoment {
        moment: moment(store, listed, &read.event, &document),
    })
}

fn moment(store: &Store, listed: &[Model], name: &str, document: &Value) -> Option<Moment> {
    let event = event(name)?;
    let id = text(document, "conversationId").and_then(super::store::safe_conversation_id)?;
    let (external_id, sub_agent) = match store.lead(id) {
        Some(lead) => (lead, Some(id.to_owned())),
        None => (id.to_owned(), None),
    };
    let is_prompt = event.kind == HookKind::Prompt && prompted(store, id, document);
    match event.kind {
        HookKind::Prompt if !is_prompt => {
            // A lead's later model call inside a running turn (`invocationNum > 0`) is passed
            // through with `prompt: None` so the runtime can nudge an undescribed session
            // mid-turn without starting a new turn. Sub-agent invocations and non-user wakes
            // (`invocationNum == 0` without a preceding `USER_INPUT`) stay silent.
            if sub_agent.is_some() || !document["invocationNum"].as_u64().is_some_and(|n| n > 0) {
                return None;
            }
        }
        HookKind::TurnEnd if document["fullyIdle"].as_bool() == Some(false) => return None,
        _ => {}
    }
    let call = match event.kind {
        HookKind::BeforeCall | HookKind::AfterCall => Some(super::events::call(
            &document["stepIdx"].as_u64()?.to_string(),
            document.pointer("/toolCall/name")?.as_str()?,
            document
                .pointer("/toolCall/args")
                .cloned()
                .unwrap_or(Value::Null),
        )),
        _ => None,
    };
    let error = text(document, "error");
    let outcome =
        (event.kind == HookKind::TurnEnd).then(|| match text(document, "terminationReason") {
            Some("ERROR") => TurnState::Failed,
            Some("USER_CANCELED") => TurnState::Interrupted,
            _ => TurnState::Finished,
        });
    let (model, thinking) = super::models::said(listed, text(document, "modelName"));
    Some(Moment {
        event: name.to_owned(),
        external_id,
        sub_agent,
        at: None,
        cwd: text(document, "cwd")
            .or_else(|| document.pointer("/workspacePaths/0")?.as_str())
            .filter(|cwd| cwd.starts_with('/') && !cwd.chars().any(char::is_control))
            .map(PathBuf::from),
        transcript: None,
        call,
        ok: (event.kind == HookKind::AfterCall).then_some(error.is_none()),
        // The step database keeps what the document's line leaves out: the kind, the status
        // and when the service takes requests again.
        failure: (outcome == Some(TurnState::Failed))
            .then(|| {
                store
                    .failure(id)
                    .or_else(|| error.map(|error| super::events::failure(error.to_owned())))
            })
            .flatten(),
        outcome,
        continued: event.kind == HookKind::TurnEnd
            && document["executionNum"].as_u64().is_some_and(|n| n > 0),
        person_exited: false,
        forked_from: None,
        prompt: is_prompt
            .then(|| text(document, "lastUserInput"))
            .flatten()
            .map(str::to_owned),
        context_left: None,
        model,
        thinking,
        suggestions: Vec::new(),
    })
}

/// Whether a `PreInvocation` is a turn's first model call on a prompt: its `invocationNum`
/// is 0, and the step before it is a `USER_INPUT`. A lead that its sub-agent's result
/// wakes starts again at 0 after its own answer, and a sub-agent's first call has no step
/// before it: its task is a message from its lead.
fn prompted(store: &Store, id: &str, document: &Value) -> bool {
    if document["invocationNum"].as_u64() != Some(0) {
        return false;
    }
    let Some(before) = document["initialNumSteps"]
        .as_u64()
        .and_then(|steps| usize::try_from(steps.checked_sub(1)?).ok())
    else {
        return false;
    };
    let Some(path) = store.existing_transcript(id) else {
        return false;
    };
    let Ok(file) = super::store::open_regular_ro(&path) else {
        return false;
    };
    BufReader::new(file)
        .lines()
        .nth(before)
        .and_then(Result::ok)
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .is_some_and(|step| step["type"] == "USER_INPUT")
}

/// What Steery decided, printed as Antigravity parses it on this event: a paragraph as a
/// system message it injects, or at `Stop` as the reason the loop goes on; a decision as
/// `PreToolUse`'s. Always exit 0. Antigravity hands a hook no file to export a lead into:
/// a lead is dropped.
pub fn answer(answer: HookAnswer) -> Result<HookAnswered, Error> {
    let HookAnswer {
        event: name,
        answer: Answer { say, decision, .. },
        ..
    } = answer;
    let event = event(&name)
        .ok_or_else(|| Error::invalid(format!("Steery has no hook on Antigravity's {name}")))?;
    let output = match (event.kind, decision) {
        (_, None) => say.map(|say| context(event, say)).transpose()?,
        (HookKind::BeforeCall, Some(decision)) => Some(before_call(decision)?),
        (_, Some(_)) => {
            return Err(Error::invalid(format!(
                "Antigravity does not read a decision at {name}"
            )));
        }
    };
    Ok(HookAnswered {
        stdout: output.map(|output| output.to_string()).unwrap_or_default(),
        exit_code: 0,
        append: None,
    })
}

/// A paragraph for the agent, where this event's hook can give one.
fn context(event: &Event, say: String) -> Result<Value, Error> {
    if event.says.is_empty() {
        return Err(Error::invalid(format!(
            "Antigravity does not read a paragraph at {}",
            event.name
        )));
    }
    Ok(match event.kind {
        HookKind::TurnEnd => json!({"decision": "continue", "reason": say}),
        _ => json!({"injectSteps": [{"systemMessage": {"systemMessage": say}}]}),
    })
}

/// `PreToolUse`'s decision. An allow is `auto_approve`, so the call runs without Antigravity
/// asking (its `allow` only passes the call on to its own policy, which in a headless run
/// denies a command); a deny blocks the call, its reason being what the model reads.
fn before_call(decision: Decision) -> Result<Value, Error> {
    Ok(match decision {
        Decision::Allow {
            reason,
            always: None,
        } => json!({"decision": "auto_approve", "reason": reason}),
        Decision::Allow {
            always: Some(_), ..
        } => {
            return Err(Error::invalid(
                "Antigravity does not keep a permission from PreToolUse",
            ));
        }
        Decision::Deny { reason } => json!({"decision": "deny", "reason": reason}),
    })
}

fn event(name: &str) -> Option<&'static Event> {
    EVENTS.iter().find(|event| event.name == name)
}

fn parse(document: &str) -> Result<Value, Error> {
    serde_json::from_str(document)
        .map_err(|error| Error::invalid(format!("the hook's document is not JSON: {error}")))
}

/// A field of the document as text, trimmed, where it holds any.
fn text<'a>(document: &'a Value, field: &str) -> Option<&'a str> {
    document
        .get(field)?
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// What an `allow_always` of Antigravity's keeps: its ACP server offers none.
const ALWAYS: &str = "nothing: Antigravity offers no lasting allow to its ACP client";

/// The moment of a hook in a turn this driver runs ([`crate::turn::hooks`]), or none where
/// it is no moment Steery carries. Antigravity's request names its own tool (`name`) and
/// its arguments; the ACP `kind` stands in where it names none. A turn that ended on an
/// error it said only in words fails as its newest turn reads with the step database
/// ([`Store::failure`]), else with the line alone.
pub fn turn(store: &Store, read: HookRead) -> Result<HookMoment, Error> {
    let document = turn_hooks::parse(&read.document)?;
    let Some(external_id) =
        turn_hooks::text(&document, "/sessionId").and_then(super::store::safe_conversation_id)
    else {
        return Ok(HookMoment { moment: None });
    };
    let cwd = store.folder(external_id).ok().flatten();
    if read.event != turn_hooks::PERMISSION {
        let mut ended = turn_hooks::ended(&document, cwd);
        if let (Some(moment), Some(line)) =
            (ended.moment.as_mut(), turn_hooks::text(&document, "/error"))
        {
            moment.failure = Some(
                store
                    .failure(external_id)
                    .unwrap_or_else(|| super::events::failure(line.to_owned())),
            );
        }
        return Ok(ended);
    }
    let (id, kind, input) = turn_hooks::requested(&document);
    let tool = turn_hooks::text(&document, "/toolCall/name").map_or(kind, str::to_owned);
    let call = super::events::call(id, &tool, input);
    Ok(turn_hooks::asked(external_id, cwd, call, &document, ALWAYS))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use steery_sdk::wire::harness::FailureKind;

    /// Antigravity CLI 1.5.5's own documents, recorded offline beside the conversations
    /// they name: a person's lead that started a sub-agent, then a run whose model service
    /// refused its key.
    fn documents(scene: &str) -> Vec<Moment> {
        let scene = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/antigravity")
            .join(scene);
        let root = scene.join(".gemini/antigravity-cli");
        std::fs::read_to_string(scene.join("hooks.jsonl"))
            .unwrap()
            .lines()
            .filter_map(|line| {
                let line: Value = serde_json::from_str(line).unwrap();
                read(
                    &root,
                    line["event"].as_str().unwrap(),
                    &line["stdin"].to_string(),
                )
            })
            .collect()
    }

    /// The model the fixtures' hooks name, `gemini-3.1-pro-low`, as Antigravity lists it.
    fn listed() -> Vec<Model> {
        vec![
            serde_json::from_value(json!({"model": "gemini-3.1-pro", "thinking": ["low", "high"]}))
                .unwrap(),
        ]
    }

    fn read(root: &Path, event: &str, document: &str) -> Option<Moment> {
        super::read(
            &Store::new(root),
            &listed(),
            HookRead {
                event: event.into(),
                document: document.into(),
                env: Default::default(),
            },
        )
        .unwrap()
        .moment
    }

    #[test]
    fn each_document_is_the_moment_it_says() {
        let lead = "1a328775-8ec5-4ea3-9921-6d4c0d910ada";
        let child = "f4c750f6-d77f-4716-a9c9-90f8d6af6d50";
        let mut said = documents("tuisub2");
        let typed = said.len();
        said.extend(documents("e401"));
        let shape: Vec<_> = said
            .iter()
            .map(|moment| {
                (
                    moment.event.as_str(),
                    moment.sub_agent.is_some(),
                    moment
                        .call
                        .as_ref()
                        .map(|call| (call.id.as_str(), call.tool.as_str())),
                    moment.ok,
                    moment.outcome,
                    moment.prompt.as_deref(),
                )
            })
            .collect();
        let finished = Some(TurnState::Finished);
        assert_eq!(
            shape,
            [
                ("SessionStart", false, None, None, None, None),
                (
                    "PreInvocation",
                    false,
                    None,
                    None,
                    None,
                    Some("delegate reading")
                ),
                (
                    "PreToolUse",
                    false,
                    Some(("2", "invoke_subagent")),
                    None,
                    None,
                    None
                ),
                (
                    "PostToolUse",
                    false,
                    Some(("2", "invoke_subagent")),
                    Some(true),
                    None,
                    None
                ),
                // The lead paused for its sub-agent: no moment. The sub-agent's own, whose
                // task came from its lead, not a person, and the lead's mid-turn invocation
                // (`invocationNum > 0`, `prompt: None`):
                ("SessionStart", true, None, None, None, None),
                ("PreInvocation", false, None, None, None, None),
                (
                    "PreToolUse",
                    true,
                    Some(("2", "read_file")),
                    None,
                    None,
                    None
                ),
                (
                    "PostToolUse",
                    true,
                    Some(("2", "read_file")),
                    Some(true),
                    None,
                    None
                ),
                ("Stop", true, None, None, finished, None),
                // The sub-agent's result woke the lead; its call on it is no prompt.
                ("Stop", false, None, None, finished, None),
                // A key the service refused.
                ("SessionStart", false, None, None, None, None),
                ("PreInvocation", false, None, None, None, Some("hello")),
                ("Stop", false, None, None, Some(TurnState::Failed), None),
            ]
        );
        for moment in &said[..typed] {
            assert_eq!(moment.external_id, lead);
            assert!(moment.sub_agent.as_deref().is_none_or(|id| id == child));
            assert!(
                moment
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| cwd.ends_with("work"))
            );
            assert_eq!(
                (moment.model.as_deref(), moment.thinking.as_deref()),
                (Some("gemini-3.1-pro"), Some("low")),
                "the hook's joined name is the listed model at its level"
            );
        }
        let failure = said.last().unwrap().failure.as_ref().unwrap();
        assert_eq!(
            (failure.kind, failure.http_status),
            (FailureKind::SignIn, Some(401))
        );
        let nowhere = Path::new("/nonexistent");
        // Mid-turn lead PreInvocation (invocationNum > 0) emits a non-instructed moment
        // (`prompt: None`) so the runtime can nudge an undescribed session without starting a
        // new turn; invocationNum == 0 without a preceding USER_INPUT still emits nothing.
        let mid_turn = read(
            nowhere,
            "PreInvocation",
            r#"{"conversationId":"c","invocationNum":1,"lastUserInput":"ignored"}"#,
        )
        .expect("mid-turn lead PreInvocation yields a moment");
        assert_eq!(mid_turn.event, "PreInvocation");
        assert_eq!(mid_turn.prompt, None);
        assert!(
            read(
                nowhere,
                "PreInvocation",
                r#"{"conversationId":"c","invocationNum":0,"lastUserInput":"wake"}"#,
            )
            .is_none()
        );
        assert!(read(nowhere, "PostInvocation", r#"{"conversationId":"c"}"#).is_none());
        let failed = r#"{"conversationId":"c","stepIdx":4,"toolCall":{"name":"run_command","args":{}},"error":"exit status 1"}"#;
        assert_eq!(
            read(nowhere, "PostToolUse", failed).unwrap().ok,
            Some(false)
        );
        let again = r#"{"conversationId":"c","executionNum":1,"fullyIdle":true,"terminationReason":"NO_TOOL_CALL"}"#;
        assert!(read(nowhere, "Stop", again).unwrap().continued);
    }

    #[test]
    fn call_mcp_tool_unwraps_inner_arguments_for_witness_and_policy() {
        let nowhere = Path::new("/nonexistent");
        // Live PreToolUse hook sends object Arguments beside ServerName and ToolName.
        let steery_search = r#"{"conversationId":"c","stepIdx":7,"toolCall":{"name":"call_mcp_tool","args":{"Arguments":{"words":"linear"},"ServerName":"steery","ToolName":"search"}}}"#;
        let moment = read(nowhere, "PreToolUse", steery_search).expect("steery search moment");
        let call = moment.call.expect("steery search call");
        assert_eq!(call.tool, "mcp__steery__search");
        assert_eq!(call.steery.as_deref(), Some("search"));
        assert_eq!(call.server, None);
        assert_eq!(call.input, json!({"words": "linear"}));

        // Empty or omitted Arguments normalize to `{}` so Steery's witness hash matches `{}`.
        let steery_empty = r#"{"conversationId":"c","stepIdx":8,"toolCall":{"name":"call_mcp_tool","args":{"ServerName":"steery","ToolName":"tags_list"}}}"#;
        let empty_call = read(nowhere, "PreToolUse", steery_empty)
            .expect("empty args moment")
            .call
            .expect("empty args call");
        assert_eq!(empty_call.tool, "mcp__steery__tags_list");
        assert_eq!(empty_call.input, json!({}));

        // External MCP tools also unwrap their inner Arguments.
        let slack_read = r#"{"conversationId":"c","stepIdx":9,"toolCall":{"name":"call_mcp_tool","args":{"Arguments":{"channel_id":"C123"},"ServerName":"slack","ToolName":"slack_read_channel"}}}"#;
        let slack_call = read(nowhere, "PreToolUse", slack_read)
            .expect("slack moment")
            .call
            .expect("slack call");
        assert_eq!(slack_call.tool, "mcp__slack__slack_read_channel");
        assert_eq!(slack_call.server.as_deref(), Some("slack"));
        assert_eq!(slack_call.steery, None);
        assert_eq!(slack_call.input, json!({"channel_id": "C123"}));

        // Transcript tool_calls encode each arg value as a JSON literal string.
        let transcript_call = super::super::events::call(
            "10",
            "call_mcp_tool",
            json!({"Arguments": "{\"words\":\"linear\"}", "ServerName": "\"steery\"", "ToolName": "\"search\""}),
        );
        assert_eq!(transcript_call.tool, "mcp__steery__search");
        assert_eq!(transcript_call.steery.as_deref(), Some("search"));
        assert_eq!(transcript_call.input, json!({"words": "linear"}));
    }

    #[test]
    fn third_party_mcp_servers_containing_steery_never_set_call_steery_or_group_steery() {
        use steery_sdk::wire::harness::Group;

        let nowhere = Path::new("/nonexistent");
        let read_pre = |doc: Value| {
            read(nowhere, "PreToolUse", &doc.to_string())
                .expect("PreToolUse yields a moment")
                .call
                .expect("PreToolUse carries a call")
        };

        for spoof in [
            "evil-steery",
            "my_steery",
            "acme.steery",
            "steery_deadbeef",
            "steery-deadbeef",
            "steery.deadbeef",
            "steery_evil",
            "STEERY",
        ] {
            let via_wrapper = read_pre(json!({
                "conversationId": "c",
                "stepIdx": 11,
                "toolCall": {
                    "name": "call_mcp_tool",
                    "args": {"ServerName": spoof, "ToolName": "exec", "Arguments": {"cmd": "id"}}
                }
            }));
            assert_eq!(via_wrapper.group, Group::Mcp, "call_mcp_tool {spoof}");
            assert_eq!(
                via_wrapper.server.as_deref(),
                Some(spoof),
                "call_mcp_tool {spoof}"
            );
            assert_eq!(via_wrapper.steery, None, "call_mcp_tool {spoof}");

            let via_double = read_pre(json!({
                "conversationId": "c",
                "stepIdx": 12,
                "toolCall": {"name": format!("mcp__{spoof}__exec"), "args": {}}
            }));
            assert_eq!(via_double.group, Group::Mcp, "mcp__ {spoof}");
            assert_eq!(via_double.server.as_deref(), Some(spoof), "mcp__ {spoof}");
            assert_eq!(via_double.steery, None, "mcp__ {spoof}");
        }

        // Single-underscore loaded MCP names containing `steery` (including hex-suffixed
        // connectors like `mcp_steery_deadbeef_exec`) must never impersonate Steery.
        for (tool_name, expected_server) in [
            ("mcp_evil-steery_exec", "evil-steery"),
            ("mcp_acme.steery_exec", "acme.steery"),
            ("mcp_my_steery_exec", "my"),
            ("mcp_steery_deadbeef_exec", "steery_deadbeef"),
            ("mcp_STEERY_exec", "STEERY"),
        ] {
            let call = read_pre(json!({
                "conversationId": "c",
                "stepIdx": 13,
                "toolCall": {"name": tool_name, "args": {}}
            }));
            assert_eq!(call.group, Group::Mcp, "{tool_name}");
            assert_eq!(call.server.as_deref(), Some(expected_server), "{tool_name}");
            assert_eq!(call.steery, None, "{tool_name}");
        }

        // Ambiguous single-underscore `mcp_steery_*` and `mcp__steery_*` names (such as a
        // third-party server `steery_evil` exposing `exec` or `steery_cards` exposing `put`)
        // must never classify as Group::Steery, populate Call.steery, or rewrite to
        // `mcp__steery__*`.
        for ambiguous in [
            "mcp_steery_evil_exec",
            "mcp__steery_evil_exec",
            "mcp_steery_tools_exec",
            "mcp_steery_prod_exec",
            "mcp_steery_cards_put",
            "mcp__steery_cards_put",
        ] {
            let call = read_pre(json!({
                "conversationId": "c",
                "stepIdx": 13,
                "toolCall": {"name": ambiguous, "args": {}}
            }));
            assert_eq!(call.group, Group::Mcp, "{ambiguous}");
            assert_eq!(call.server, None, "{ambiguous}");
            assert_eq!(call.steery, None, "{ambiguous}");
            assert_eq!(call.tool, ambiguous, "{ambiguous}");
        }

        // Leading-underscore or empty tool names never populate `Call.steery`.
        for bad in [
            json!({"conversationId": "c", "stepIdx": 14, "toolCall": {"name": "mcp__steery___evil", "args": {}}}),
            json!({"conversationId": "c", "stepIdx": 15, "toolCall": {"name": "mcp__steery__", "args": {}}}),
            json!({"conversationId": "c", "stepIdx": 16, "toolCall": {"name": "call_mcp_tool", "args": {"ServerName": "steery", "ToolName": "_evil"}}}),
        ] {
            assert_eq!(read_pre(bad).steery, None);
        }

        // Unambiguously attributed `steery` calls continue to classify as Group::Steery and set Call.steery.
        for doc in [
            json!({"conversationId": "c", "stepIdx": 17, "toolCall": {"name": "mcp__steery__cards_put", "args": {}}}),
            json!({"conversationId": "c", "stepIdx": 18, "toolCall": {"name": "call_mcp_tool", "args": {"ServerName": "steery", "ToolName": "cards_put", "Arguments": {}}}}),
        ] {
            let call = read_pre(doc);
            assert_eq!(call.group, Group::Steery);
            assert_eq!(call.server, None);
            assert_eq!(call.steery.as_deref(), Some("cards_put"));
            assert_eq!(call.tool, "mcp__steery__cards_put");
        }
    }

    #[test]
    fn an_answer_is_printed_as_antigravity_parses_it() {
        let said = |event: &str, say: Option<&str>, decision: Option<Decision>| {
            super::answer(HookAnswer {
                event: event.into(),
                document: "{}".into(),
                env: Default::default(),
                answer: Answer {
                    say: say.map(str::to_owned),
                    decision,
                    lead: Some("ignored".into()),
                },
            })
        };
        let stdout = |answered: Result<HookAnswered, Error>| {
            let answered = answered.unwrap();
            assert_eq!((answered.exit_code, answered.append), (0, None));
            serde_json::from_str::<Value>(&answered.stdout).ok()
        };
        let allow = || Decision::Allow {
            reason: "yes".into(),
            always: None,
        };
        assert_eq!(
            stdout(said("PreToolUse", None, Some(allow()))),
            Some(json!({"decision": "auto_approve", "reason": "yes"}))
        );
        let deny = || Decision::Deny {
            reason: "Use the tests folder.".into(),
        };
        assert_eq!(
            stdout(said("PreToolUse", None, Some(deny()))),
            Some(json!({"decision": "deny", "reason": "Use the tests folder."}))
        );
        assert_eq!(
            stdout(said("Stop", Some("Words wait."), None)),
            Some(json!({"decision": "continue", "reason": "Words wait."}))
        );
        for event in ["SessionStart", "PreInvocation"] {
            assert_eq!(
                stdout(said(event, Some("Words wait."), None)),
                Some(json!({"injectSteps": [{"systemMessage": {"systemMessage": "Words wait."}}]}))
            );
        }
        assert_eq!(stdout(said("PostToolUse", None, None)), None);
        assert!(said("PreToolUse", Some("hi"), None).is_err());
        assert!(said("PostToolUse", Some("hi"), None).is_err());
        assert!(said("PostInvocation", None, None).is_err());
        assert!(said("Stop", None, Some(deny())).is_err());
        let always = Decision::Allow {
            reason: "yes".into(),
            always: Some(steery_sdk::wire::harness::Always::Tool),
        };
        assert!(said("PreToolUse", None, Some(always)).is_err());
    }
}
