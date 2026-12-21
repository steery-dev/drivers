//! Codex's hooks: which of its moments Steery reads, the document Codex hands a hook, and
//! what a hook prints back.
//!
//! Codex reads `hooks.json` beside its `config.toml` in the shape Claude Code's settings
//! use, and hands each hook a JSON document on standard input: `session_id`, `cwd`,
//! `hook_event_name`, `model` (the moment's, kept on the Moment as state), and per moment
//! `prompt`, `tool_name`, `tool_input`, `tool_response`, `tool_use_id`,
//! `stop_hook_active`. Codex sends no `permission_suggestions`, so a permission moment
//! offers none. A sub-agent's moments come under its
//! lead's `session_id` with its own `agent_id`. A thread Codex runs for itself (`/review`, its
//! guardian reviewer, a compaction) runs the same hooks under its lead's `session_id` with no
//! `agent_id`: its rollout's `session_meta` names its own thread, which makes it a sub-agent
//! too. A fork's `SessionStart` says `source: "fork"`; its rollout names the parent.
//!
//! It reads a paragraph back for its agent on `SessionStart` and `UserPromptSubmit`
//! (`hookSpecificOutput.additionalContext`) and keeps a turn going at `Stop` only on
//! `decision: "block"` with the paragraph as `reason` (codex-rs `hooks/src/schema.rs`
//! `StopCommandOutputWire`). `PreToolUse` takes a `permissionDecision`, and
//! `PermissionRequest` a `decision` with a `behavior` and, on a no, a `message`. A yes
//! is a plain `allow` for this call only: Codex fails closed on `updatedPermissions`.

use serde_json::{Value, json};
use steery_sdk::Error;
use steery_sdk::wire::harness::{
    Answer, Decision, Hook, HookAnswer, HookAnswered, HookKind, HookMoment, HookRead, Moment, Says,
    TurnState, Via,
};

use crate::{calls, rollout};

/// How long Codex waits for a hook that writes one small file.
pub const QUICK: u32 = 5;
/// The most Codex waits on a `SessionEnd` or `Interrupt` hook.
pub const ENDING: u32 = 3;
/// How long Codex waits on a moment a person may answer from Steery: the runtime answers
/// within it, by enough that what Codex reads is always the runtime's answer. About 24
/// days, within a 32-bit count of milliseconds: the person's card stays open exactly while
/// Codex waits on the hook, and one handed back is refused in a Steery-driven turn.
pub const ASKING: u32 = (i32::MAX / 1000) as u32;

/// The characters of one paragraph Codex keeps whole. It counts 4 bytes a token and keeps a
/// hook's `additionalContext`, and a `Stop` reason, to 2,500 tokens: 10,000 bytes. A longer
/// one it saves to a file and replaces with a head and tail and the file's path (codex-rs
/// `hooks/src/output_spill.rs`, `utils/string/src/truncate.rs`). A character is up to 4
/// bytes, and Steery's paragraphs hold 3-byte ones (`─`, `→`): only 2,500 characters always
/// fit. A part past them the runtime says as the command that prints it.
const ROOM: u32 = 2_500;

/// Every moment of Codex's Steery reads, its kind, and what it can say there under a protocol
/// older than 17 ([`steery_sdk::WORDS`]); from 17 none says `notice`, which the runtime no
/// longer gives.
const EVENTS: [(&str, HookKind, &[Says]); 8] = [
    (
        "SessionStart",
        HookKind::SessionStart,
        &[Says::Context, Says::Notice],
    ),
    (
        "UserPromptSubmit",
        HookKind::Prompt,
        &[Says::Context, Says::Notice],
    ),
    ("PreToolUse", HookKind::BeforeCall, &[]),
    ("PostToolUse", HookKind::AfterCall, &[]),
    ("PermissionRequest", HookKind::Permission, &[]),
    // Codex keeps a turn going at its end with a paragraph.
    ("Stop", HookKind::TurnEnd, &[Says::Context]),
    // Fires in place of `Stop` when the person interrupts the turn.
    ("Interrupt", HookKind::TurnEnd, &[]),
    ("SessionEnd", HookKind::SessionEnd, &[]),
];

/// Direct app-server JSON-RPC client-request events mediated by `codex turn` / `codex door`
/// via `<hook> <method>` (never written to `~/.codex/hooks.json`).
const DIRECT_EVENTS: [(&str, HookKind); 5] = [
    ("item/commandExecution/requestApproval", HookKind::Permission),
    ("item/permissions/requestApproval", HookKind::Permission),
    ("item/fileChange/requestApproval", HookKind::Permission),
    ("execCommandApproval", HookKind::Permission),
    ("applyPatchApproval", HookKind::Permission),
];

/// The seconds Codex gives a hook on `event`, as `setup/plan` writes it.
pub fn timeout(event: &str) -> u32 {
    match event {
        "SessionEnd" | "Interrupt" => ENDING,
        "PreToolUse" | "PermissionRequest" => ASKING,
        other if DIRECT_EVENTS.iter().any(|(name, _)| *name == other) => ASKING,
        _ => QUICK,
    }
}

/// The hooks as `initialize` declares them under the `protocol` picked.
pub fn declared(protocol: u32) -> Vec<Hook> {
    let words = steery_driver_common::program::words(protocol);
    let mut hooks: Vec<Hook> = EVENTS
        .iter()
        .map(|(event, kind, says)| Hook {
            event: (*event).into(),
            kind: *kind,
            via: Via::Command,
            says: says
                .iter()
                .copied()
                .filter(|say| !(words && *say == Says::Notice))
                .collect(),
            waits: (timeout(event) == ASKING).then_some(ASKING),
            env: Vec::new(),
            room: (words && says.contains(&Says::Context)).then_some(ROOM),
            // Codex fails closed on a `PermissionRequest` answer with `updatedPermissions`
            // (0.166.0), so a yes covers its one call: Codex keeps neither scope.
            keeps: (*kind == HookKind::Permission && protocol >= steery_sdk::KEEPS).then(Vec::new),
        })
        .collect();
    hooks.extend(DIRECT_EVENTS.iter().map(|(event, kind)| Hook {
        event: (*event).into(),
        kind: *kind,
        via: Via::Command,
        says: Vec::new(),
        waits: Some(ASKING),
        env: Vec::new(),
        room: None,
        keeps: (protocol >= steery_sdk::KEEPS).then(Vec::new),
    }));
    hooks
}

/// Every event setup writes a hook on (`~/.codex/hooks.json`).
pub fn events() -> impl Iterator<Item = &'static str> {
    EVENTS.iter().map(|(event, _, _)| *event)
}

fn kind_of(event: &str) -> Option<HookKind> {
    EVENTS
        .iter()
        .find(|(name, _, _)| *name == event)
        .map(|(_, kind, _)| *kind)
        .or_else(|| {
            DIRECT_EVENTS
                .iter()
                .find(|(name, _)| *name == event)
                .map(|(_, kind)| *kind)
        })
}

fn text<'a>(document: &'a Value, key: &str) -> Option<&'a str> {
    document
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// `hook/read`: the moment a document is, or none where it is no moment Steery carries, under
/// the protocol `picked`.
pub fn read(read: HookRead, picked: u32) -> Result<HookMoment, Error> {
    let Some(kind) = kind_of(&read.event) else {
        return Ok(HookMoment { moment: None });
    };
    let Ok(document) = serde_json::from_str::<Value>(&read.document) else {
        return Ok(HookMoment { moment: None });
    };
    if DIRECT_EVENTS.iter().any(|(name, _)| *name == read.event) {
        return Ok(read_direct(&read.event, &document));
    }
    let Some(external_id) = text(&document, "session_id") else {
        return Ok(HookMoment { moment: None });
    };
    let absolute = |key: &str| {
        text(&document, key)
            .filter(|path| path.starts_with('/') && !path.chars().any(char::is_control))
            .map(std::path::PathBuf::from)
    };
    let call = matches!(
        kind,
        HookKind::BeforeCall | HookKind::AfterCall | HookKind::Permission
    )
    .then(|| {
        let tool = text(&document, "tool_name")?;
        Some(calls::call(
            text(&document, "tool_use_id").unwrap_or_default(),
            tool,
            document.get("tool_input").cloned().unwrap_or(Value::Null),
        ))
    })
    .flatten();
    let agent = text(&document, "agent_id");
    let fork = steery_driver_common::program::words(picked)
        && kind == HookKind::SessionStart
        && text(&document, "source") == Some("fork");
    // Only a document that names no agent, or a fork's start, needs its rollout's first record.
    let head = (agent.is_none() || fork)
        .then(|| rollout::meta_of(&absolute("transcript_path")?))
        .flatten();
    let sub_agent = match agent {
        Some(agent) => Some(agent.to_owned()),
        None => head
            .as_ref()
            .filter(|head| head.sub_agent() && head.session_id.as_deref() == Some(external_id))
            .and_then(|head| head.id.clone()),
    };
    let moment = Moment {
        event: read.event.clone(),
        external_id: external_id.to_owned(),
        sub_agent: sub_agent.filter(|agent| agent != external_id),
        at: None,
        cwd: absolute("cwd"),
        // Codex keeps every rollout under its own home, which `sessions/list` reads.
        transcript: None,
        call,
        ok: (kind == HookKind::AfterCall).then(|| succeeded(document.get("tool_response"))),
        outcome: match read.event.as_str() {
            "Stop" => Some(TurnState::Finished),
            "Interrupt" => Some(TurnState::Interrupted),
            _ => None,
        },
        continued: kind == HookKind::TurnEnd
            && document.get("stop_hook_active").and_then(Value::as_bool) == Some(true),
        // Codex says `other` for every way a session ends: nothing is its person's word.
        person_exited: false,
        forked_from: fork
            .then(|| head.as_ref()?.parent().map(str::to_owned))
            .flatten(),
        prompt: (kind == HookKind::Prompt)
            .then(|| document.get("prompt").and_then(Value::as_str))
            .flatten()
            .map(str::to_owned),
        context_left: None,
        // Codex names the model each moment runs on, and no thinking level.
        model: text(&document, "model").map(str::to_owned),
        thinking: None,
        failure: None,
        // Codex sends no `permission_suggestions`: it offers no standing scope.
        suggestions: Vec::new(),
    };
    Ok(HookMoment {
        moment: Some(moment),
    })
}

/// Whether a call's response says it worked: an object's own `success`, `is_error` or
/// `exit_code`; anything else is taken as done.
fn succeeded(response: Option<&Value>) -> bool {
    let Some(response) = response else {
        return true;
    };
    if let Some(success) = response.get("success").and_then(Value::as_bool) {
        return success;
    }
    if response.get("is_error").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    response
        .get("exit_code")
        .and_then(Value::as_i64)
        .is_none_or(|code| code == 0)
}

/// `hook/answer`: what the hook prints for what the runtime decided. Codex reads a
/// non-zero exit as a hook that failed, so the exit is always 0.
pub fn answer(answer: HookAnswer) -> Result<HookAnswered, Error> {
    let document = serde_json::from_str::<Value>(&answer.document).ok();
    let printed = printed(&answer.event, document.as_ref(), &answer.answer);
    Ok(HookAnswered {
        stdout: printed.map(|value| value.to_string()).unwrap_or_default(),
        exit_code: 0,
        append: None,
    })
}

fn read_direct(event: &str, document: &Value) -> HookMoment {
    let Some(external_id) = text(document, "threadId")
        .or_else(|| text(document, "conversationId"))
        .or_else(|| text(document, "session_id"))
    else {
        return HookMoment { moment: None };
    };
    let cwd = text(document, "cwd")
        .filter(|path| path.starts_with('/') && !path.chars().any(char::is_control))
        .map(std::path::PathBuf::from);
    let call_id = text(document, "itemId")
        .or_else(|| text(document, "callId"))
        .unwrap_or_default();
    let call = match event {
        "item/commandExecution/requestApproval" | "execCommandApproval" => {
            let mut input = serde_json::Map::new();
            if let Some(cmd) = document.get("command").filter(|v| !v.is_null()) {
                input.insert("command".to_owned(), cmd.clone());
            } else if let Some(cmd) = document.get("parsedCmd").filter(|v| !v.is_null()) {
                input.insert("command".to_owned(), cmd.clone());
            }
            if let Some(reason) = document.get("reason").filter(|v| !v.is_null()) {
                input.insert("reason".to_owned(), reason.clone());
            }
            if let Some(perms) = document
                .get("additionalPermissions")
                .or_else(|| document.get("additional_permissions"))
                .filter(|v| !v.is_null())
            {
                input.insert("additional_permissions".to_owned(), perms.clone());
            }
            input.insert("sandbox_permissions".to_owned(), json!("require_escalated"));
            calls::call(call_id, "Bash", Value::Object(input))
        }
        "item/permissions/requestApproval" => {
            let mut input = serde_json::Map::new();
            if let Some(perms) = document.get("permissions").filter(|v| !v.is_null()) {
                input.insert("permissions".to_owned(), perms.clone());
            }
            if let Some(reason) = document.get("reason").filter(|v| !v.is_null()) {
                input.insert("reason".to_owned(), reason.clone());
            }
            calls::call(call_id, "Permissions", Value::Object(input))
        }
        "item/fileChange/requestApproval" | "applyPatchApproval" => {
            calls::call(call_id, "FileChange", document.clone())
        }
        _ => return HookMoment { moment: None },
    };
    HookMoment {
        moment: Some(Moment {
            event: event.to_owned(),
            external_id: external_id.to_owned(),
            sub_agent: None,
            at: None,
            cwd,
            transcript: None,
            call: Some(call),
            ok: None,
            outcome: None,
            continued: false,
            person_exited: false,
            forked_from: None,
            prompt: None,
            context_left: None,
            model: None,
            thinking: None,
            failure: None,
            suggestions: Vec::new(),
        }),
    }
}

fn printed(event: &str, document: Option<&Value>, answer: &Answer) -> Option<Value> {
    let say = answer.say.as_deref().filter(|say| !say.trim().is_empty());
    match (event, &answer.decision) {
        ("Stop", _) => say.map(|say| json!({"decision": "block", "reason": say})),
        // Codex runs a call no hook denied, and reads `permissionDecision: allow` as
        // unsupported (it is reserved for a hook that rewrites the call's input), so an
        // allow prints nothing.
        ("PreToolUse", Some(Decision::Allow { .. })) => None,
        ("PreToolUse", Some(Decision::Deny { reason })) => {
            let mut output = json!({
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            });
            if let Some(say) = say {
                output["additionalContext"] = json!(say);
            }
            Some(json!({"hookSpecificOutput": output}))
        }
        ("PermissionRequest", Some(decision)) => {
            let decision = match decision {
                // Codex fails closed on `updatedPermissions` (and on `updatedInput` and
                // `interrupt`), so a yes covers this call only, whatever `always` says.
                Decision::Allow { .. } => json!({"behavior": "allow"}),
                Decision::Deny { reason } => json!({"behavior": "deny", "message": reason}),
            };
            Some(json!({"hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": decision,
            }}))
        }
        (
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval",
            Some(decision),
        ) => Some(match decision {
            // Single-use accept only: never `acceptForSession` or execpolicy amendments.
            Decision::Allow { .. } => json!({"decision": "accept"}),
            Decision::Deny { .. } => json!({"decision": "decline"}),
        }),
        ("item/permissions/requestApproval", Some(decision)) => Some(match decision {
            // Grant only the exact requested permissions scoped strictly to this turn.
            Decision::Allow { .. } => {
                let perms = document
                    .and_then(|d| d.get("permissions"))
                    .filter(|v| v.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                json!({"permissions": perms, "scope": "turn"})
            }
            Decision::Deny { .. } => json!({"permissions": {}, "scope": "turn"}),
        }),
        ("execCommandApproval" | "applyPatchApproval", Some(decision)) => Some(match decision {
            Decision::Allow { .. } => json!({"decision": "approved"}),
            Decision::Deny { .. } => json!({"decision": "denied"}),
        }),
        ("SessionStart" | "UserPromptSubmit", _) => say.map(
            |say| json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": say}}),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use steery_sdk::wire::harness::Always;

    fn moment(event: &str, document: Value) -> Option<Moment> {
        read(
            HookRead {
                event: event.into(),
                document: document.to_string(),
                env: BTreeMap::new(),
            },
            steery_sdk::SIGNED_IN_AT,
        )
        .unwrap()
        .moment
    }

    fn said(event: &str, document: Value, answer: Answer) -> String {
        super::answer(HookAnswer {
            event: event.into(),
            document: document.to_string(),
            env: BTreeMap::new(),
            answer,
        })
        .unwrap()
        .stdout
    }

    /// Codex's document as Codex 0.155.1 wrote it on 2026-09-28: the call it is at, its
    /// tool named as the transcript names it, and its id.
    #[test]
    fn a_codex_document_reads_as_its_moment() {
        let codex = json!({"session_id": "019d", "transcript_path": "/tmp/r.jsonl", "cwd": "/tmp/ra/codexwork",
            "hook_event_name": "PostToolUse", "model": "gpt-5.5", "tool_name": "multi_agent_v1wait_agent",
            "tool_input": {"targets": ["a"]}, "tool_response": {"status": {}}, "tool_use_id": "call_1"});
        let read = moment("PostToolUse", codex.clone()).unwrap();
        assert_eq!(read.external_id, "019d");
        assert_eq!(read.model.as_deref(), Some("gpt-5.5"));
        assert_eq!(
            read.cwd.as_deref(),
            Some(std::path::Path::new("/tmp/ra/codexwork"))
        );
        let call = read.call.unwrap();
        assert_eq!(
            (call.id.as_str(), call.tool.as_str()),
            ("call_1", "wait_agent")
        );
        assert_eq!(read.ok, Some(true));
        assert!(moment("Unhooked", codex.clone()).is_none());
        assert!(
            moment("PostToolUse", json!({"cwd": "/w"})).is_none(),
            "names no conversation"
        );
        // A sub-agent's moment comes under its lead with its own id.
        let mut led = codex;
        led["agent_id"] = json!("child");
        assert_eq!(
            moment("PostToolUse", led).unwrap().sub_agent.as_deref(),
            Some("child")
        );
    }

    /// A turn's end says how it ended and whether a hook already kept it going.
    #[test]
    fn a_turn_s_end_says_how_and_whether_it_was_kept_going() {
        let stop = moment("Stop", json!({"session_id": "s", "stop_hook_active": true})).unwrap();
        assert_eq!(stop.outcome, Some(TurnState::Finished));
        assert!(stop.continued);
        let interrupt = moment("Interrupt", json!({"session_id": "s"})).unwrap();
        assert_eq!(interrupt.outcome, Some(TurnState::Interrupted));
        let ended = moment("SessionEnd", json!({"session_id": "s", "reason": "other"})).unwrap();
        assert!(!ended.person_exited, "Codex always says `other`");
        let prompt = moment(
            "UserPromptSubmit",
            json!({"session_id": "s", "prompt": "go"}),
        )
        .unwrap();
        assert_eq!(prompt.prompt.as_deref(), Some("go"));
    }

    /// Codex's `Stop` keeps a turn going only on `decision: "block"`; a prompt and a
    /// start take the paragraph as context; a moment Codex reads nothing back from
    /// prints nothing.
    #[test]
    fn a_paragraph_is_printed_in_the_document_codex_parses() {
        let say = Answer {
            say: Some("Steery: describe this".into()),
            ..Answer::default()
        };
        let doc = json!({"session_id": "s"});
        let stop: Value = serde_json::from_str(&said("Stop", doc.clone(), say.clone())).unwrap();
        assert_eq!(
            stop,
            json!({"decision": "block", "reason": "Steery: describe this"})
        );
        let start: Value =
            serde_json::from_str(&said("SessionStart", doc.clone(), say.clone())).unwrap();
        assert_eq!(
            start["hookSpecificOutput"]["additionalContext"],
            "Steery: describe this"
        );
        assert_eq!(said("PostToolUse", doc.clone(), say), "");
        assert_eq!(
            said("Stop", doc, Answer::default()),
            "",
            "an empty answer says nothing"
        );
    }

    /// A yes is a plain allow for this call, whatever `always` says, as Codex fails closed
    /// on `updatedPermissions`; a no carries its reason; a question answered in Steery
    /// denies the tool with the answer.
    #[test]
    fn decisions_are_printed_as_codex_reads_them() {
        let doc = json!({"session_id": "s", "tool_name": "Bash"});
        let allow = |always| Answer {
            decision: Some(Decision::Allow {
                reason: "yes".into(),
                always,
            }),
            ..Answer::default()
        };
        for always in [
            None,
            Some(Always::Suggestion(0)),
            Some(Always::Tool),
            Some(Always::Everything),
        ] {
            let printed: Value =
                serde_json::from_str(&said("PermissionRequest", doc.clone(), allow(always)))
                    .unwrap();
            assert_eq!(
                printed,
                json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest",
                    "decision": {"behavior": "allow"}}}),
                "{always:?}"
            );
        }
        let printed: Value = serde_json::from_str(&said(
            "PermissionRequest",
            doc.clone(),
            Answer {
                decision: Some(Decision::Deny {
                    reason: "that would wipe the cache".into(),
                }),
                ..Answer::default()
            },
        ))
        .unwrap();
        assert_eq!(
            printed,
            json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest",
                "decision": {"behavior": "deny", "message": "that would wipe the cache"}}})
        );
        let printed: Value = serde_json::from_str(&said(
            "PreToolUse",
            doc.clone(),
            Answer {
                decision: Some(Decision::Deny {
                    reason: "They chose One".into(),
                }),
                ..Answer::default()
            },
        ))
        .unwrap();
        assert_eq!(printed["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            printed["hookSpecificOutput"]["permissionDecisionReason"],
            "They chose One"
        );
        assert_eq!(
            said("PreToolUse", doc, allow(None)),
            "",
            "Codex reads an allow before a call as unsupported: nothing is printed"
        );
    }

    /// Codex sends no `permission_suggestions`: a permission moment offers none.
    #[test]
    fn a_permission_moment_offers_no_suggestions() {
        let doc = json!({"session_id": "s", "tool_name": "Bash", "tool_use_id": "c1"});
        let read = moment("PermissionRequest", doc).expect("a moment");
        assert!(read.suggestions.is_empty());
    }

    /// Codex stops listening to a `SessionEnd` or `Interrupt` hook after three seconds,
    /// and a moment a person may answer waits as long as the runtime needs.
    #[test]
    fn every_hook_is_given_the_deadline_codex_honours() {
        assert_eq!(timeout("SessionEnd"), 3);
        assert_eq!(timeout("Interrupt"), 3);
        assert_eq!(timeout("Stop"), 5);
        let waits: Vec<(String, Option<u32>)> = declared(steery_sdk::KEEPS)
            .into_iter()
            .map(|hook| (hook.event, hook.waits))
            .filter(|(_, w)| w.is_some())
            .collect();
        assert_eq!(
            waits,
            [
                ("PreToolUse".into(), Some(ASKING)),
                ("PermissionRequest".into(), Some(ASKING)),
                ("item/commandExecution/requestApproval".into(), Some(ASKING)),
                ("item/permissions/requestApproval".into(), Some(ASKING)),
                ("item/fileChange/requestApproval".into(), Some(ASKING)),
                ("execCommandApproval".into(), Some(ASKING)),
                ("applyPatchApproval".into(), Some(ASKING)),
            ]
        );
    }

    #[test]
    fn direct_server_requests_read_and_answer_single_use_only() {
        let cmd_doc = json!({
            "threadId": "019d",
            "itemId": "call_cmd",
            "cwd": "/tmp/work",
            "command": "osascript -e 'return \"gui-ok\"'",
            "reason": "run AppleScript"
        });
        let read = moment("item/commandExecution/requestApproval", cmd_doc.clone())
            .expect("direct command approval moment");
        assert_eq!(read.external_id, "019d");
        let call = read.call.expect("call");
        assert_eq!(call.id, "call_cmd");
        assert_eq!(call.tool, "Bash");
        assert_eq!(call.input["sandbox_permissions"], "require_escalated");

        let allow = said(
            "item/commandExecution/requestApproval",
            cmd_doc.clone(),
            Answer {
                say: None,
                decision: Some(Decision::Allow {
                    reason: "ok".into(),
                    always: Some(Always::Everything),
                }),
                lead: None,
            },
        );
        assert_eq!(
            serde_json::from_str::<Value>(&allow).unwrap(),
            json!({"decision": "accept"})
        );
        let deny = said(
            "item/commandExecution/requestApproval",
            cmd_doc,
            Answer {
                say: None,
                decision: Some(Decision::Deny {
                    reason: "denied".into(),
                }),
                lead: None,
            },
        );
        assert_eq!(
            serde_json::from_str::<Value>(&deny).unwrap(),
            json!({"decision": "decline"})
        );

        let perm_doc = json!({
            "threadId": "019d",
            "itemId": "call_perm",
            "cwd": "/tmp/work",
            "permissions": {"network": {"enabled": true}},
            "reason": "need network"
        });
        let perm_allow = said(
            "item/permissions/requestApproval",
            perm_doc.clone(),
            Answer {
                say: None,
                decision: Some(Decision::Allow {
                    reason: "ok".into(),
                    always: None,
                }),
                lead: None,
            },
        );
        assert_eq!(
            serde_json::from_str::<Value>(&perm_allow).unwrap(),
            json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"})
        );
        let perm_deny = said(
            "item/permissions/requestApproval",
            perm_doc,
            Answer {
                say: None,
                decision: Some(Decision::Deny {
                    reason: "nope".into(),
                }),
                lead: None,
            },
        );
        assert_eq!(
            serde_json::from_str::<Value>(&perm_deny).unwrap(),
            json!({"permissions": {}, "scope": "turn"})
        );
    }
}
