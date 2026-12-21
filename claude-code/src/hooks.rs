//! Claude Code's hooks: which of its moments Steery reads, what a moment's document says
//! (`hook/read`), and how Steery's answer is printed back for Claude Code to parse
//! (`hook/answer`). Claude Code runs each hook as a shell command with one JSON document
//! on standard input, the conversation's own id in its `session_id`, and reads the
//! hook's standard output as JSON.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use steery_sdk::Error;
use steery_sdk::wire::harness::{
    Always, Answer, Append, Decision, Failure, FailureKind, Hook, HookAnswer, HookAnswered,
    HookKind, HookMoment, HookRead, Moment, Says, Suggestion, TurnState, Via,
};

use crate::transcripts::Store;

/// The file Claude Code hands a `SessionStart` hook; its shell sources what is appended
/// there before every command the agent runs.
const ENV_FILE: &str = "CLAUDE_ENV_FILE";
/// The variable naming a process's lead (PROTOCOL.md §3.3), which the runtime reads off
/// the hook's own process.
const LEAD: &str = "STEERY_LEAD";
/// Cursor runs the hooks of Claude Code's `settings.json` files as its own, under its own
/// chat id. It sets this variable only for a hook's process (`buildHookEnvironment`,
/// `cursor-agent` 2026.07.01) and writes `cursor_version` in every document; Claude Code
/// does neither. The only Cursor variable the driver names: the runtime passes no other,
/// so the sign-in token Cursor also hands its hooks (`CURSOR_ACCESS_TOKEN`) never reaches it.
const CURSOR: &str = "CURSOR_VERSION";

/// How long Claude Code gives a hook that only says a moment happened: it writes one
/// note, and a harness held up behind Steery is the one thing it must never cost a person.
const SAYS_WAITS: u32 = 5;
/// How long Claude Code gives a hook that may put the call to a person, who answers from
/// a phone; the runtime answers within `waits - 90`. As long as Claude Code's timer holds
/// (a 32-bit count of milliseconds, about 24 days): the person's card stays open exactly
/// while Claude Code waits on the hook, and a session Steery runs in the background has
/// no terminal for a prompt handed back. At 2,100 s a Bash permission's card went unread
/// after 33 minutes, Steery withdrew it, and Claude Code waited on its own prompt for good
/// (2026-11-02).
const ASKS_WAITS: u32 = (i32::MAX / 1000) as u32;

/// The characters of one paragraph Claude Code keeps whole. Longer `additionalContext` it
/// saves to a file and replaces with the file's path and a 2,000-character preview, and it
/// cuts a `PreCompact` hook's output there (https://code.claude.com/docs/en/hooks, "JSON
/// output", "PreCompact output").
const ROOM: u32 = 10_000;

/// One of Claude Code's hook events Steery is hooked on.
pub(crate) struct Event {
    pub(crate) name: &'static str,
    kind: HookKind,
    says: &'static [Says],
    /// What a driver that picked a protocol older than 17 ([`steery_sdk::WORDS`]) declares
    /// this event to say; none where the event is 17's.
    before: Option<&'static [Says]>,
    /// The `timeout` setup writes on its hook, in seconds, as Claude Code reads it.
    pub(crate) waits: u32,
}

/// Every event Claude Code fires once per moment that Steery reads, in the order setup
/// writes them. Claude Code reads a hook's `additionalContext` on `SessionStart`,
/// `UserPromptSubmit`, `PostToolUse`, `PostToolUseFailure` and `SubagentStart`, goes on
/// from a `Stop` or `SubagentStop` that gives one, and reads a `PreCompact` hook's output
/// as its instructions for the summary.
pub(crate) const EVENTS: [Event; 14] = [
    Event {
        name: "SessionStart",
        kind: HookKind::SessionStart,
        says: &[Says::Context],
        before: Some(&[Says::Context, Says::Notice]),
        waits: SAYS_WAITS,
    },
    Event {
        name: "UserPromptSubmit",
        kind: HookKind::Prompt,
        says: &[Says::Context],
        before: Some(&[Says::Context, Says::Notice]),
        waits: SAYS_WAITS,
    },
    // Both the moment a call is about to run and the moment Steery may put
    // `AskUserQuestion` or `ExitPlanMode` to a person instead.
    Event {
        name: "PreToolUse",
        kind: HookKind::BeforeCall,
        says: &[],
        before: Some(&[]),
        waits: ASKS_WAITS,
    },
    // Words for a conversation Steery started reach it deep in a tool loop as a call comes back.
    Event {
        name: "PostToolUse",
        kind: HookKind::AfterCall,
        says: &[Says::Context, Says::Calls, Says::Working],
        before: Some(&[Says::Notice, Says::Calls, Says::Working]),
        waits: SAYS_WAITS,
    },
    // Fires in place of `PostToolUse` when the call fails.
    Event {
        name: "PostToolUseFailure",
        kind: HookKind::AfterCall,
        says: &[Says::Context, Says::Working],
        before: Some(&[Says::Notice, Says::Working]),
        waits: SAYS_WAITS,
    },
    Event {
        name: "PermissionRequest",
        kind: HookKind::Permission,
        says: &[],
        before: Some(&[]),
        waits: ASKS_WAITS,
    },
    Event {
        name: "Notification",
        kind: HookKind::Notification,
        says: &[],
        before: Some(&[]),
        waits: SAYS_WAITS,
    },
    Event {
        name: "Stop",
        kind: HookKind::TurnEnd,
        says: &[Says::Context],
        before: Some(&[Says::Context]),
        waits: SAYS_WAITS,
    },
    // The turn ended in a failure; Claude Code reads nothing back from it.
    Event {
        name: "StopFailure",
        kind: HookKind::TurnEnd,
        says: &[],
        before: Some(&[]),
        waits: SAYS_WAITS,
    },
    Event {
        name: "SessionEnd",
        kind: HookKind::SessionEnd,
        says: &[],
        before: Some(&[]),
        waits: SAYS_WAITS,
    },
    // A Task sub-agent starting, fired in its lead's hooks with the lead's `session_id`
    // beside the sub-agent's own `agent_id`: where the sub-agent is told its lines go.
    Event {
        name: "SubagentStart",
        kind: HookKind::SubAgentStart,
        says: &[Says::Context],
        before: Some(&[Says::Context]),
        waits: SAYS_WAITS,
    },
    // A sub-agent about to stop, under its lead's `session_id` beside its own `agent_id`:
    // its words keep the sub-agent going once more.
    Event {
        name: "SubagentStop",
        kind: HookKind::SubAgentEnd,
        says: &[Says::Context],
        before: None,
        waits: SAYS_WAITS,
    },
    // Claude Code is about to summarise the conversation, asked (`/compact`) or on its own.
    Event {
        name: "PreCompact",
        kind: HookKind::Compacting,
        says: &[Says::Context],
        before: None,
        waits: SAYS_WAITS,
    },
    // The session's model changed: `/model`, an automatic fallback, a resume restoring it
    // (Claude Code 2.1.251 on; an older one ignores the entry). `SessionStart` names the
    // model a session opens on, where it does.
    Event {
        name: "PostModelSwitch",
        kind: HookKind::Changed,
        says: &[],
        before: Some(&[]),
        waits: SAYS_WAITS,
    },
];

/// Every event Steery is hooked on under the protocol `picked`, with what it says there.
pub(crate) fn declared(picked: u32) -> impl Iterator<Item = (&'static Event, &'static [Says])> {
    let words = steery_driver_common::program::words(picked);
    EVENTS.iter().filter_map(move |event| match words {
        true => Some((event, event.says)),
        false => event.before.map(|says| (event, says)),
    })
}

/// The hooks `initialize` declares under the protocol `picked`.
pub fn table(picked: u32) -> Vec<Hook> {
    let words = steery_driver_common::program::words(picked);
    declared(picked)
        .map(|(event, says)| Hook {
            event: event.name.to_owned(),
            kind: event.kind,
            via: Via::Command,
            says: says.to_vec(),
            waits: Some(event.waits),
            // Every hook is told whether Cursor runs it; only a start is handed the file a
            // lead is appended to.
            env: std::iter::once(CURSOR)
                .chain((event.kind == HookKind::SessionStart).then_some(ENV_FILE))
                .map(str::to_owned)
                .collect(),
            // Standing approvals live in Steery's signed `policy_envelopes`, not raw
            // harness-local session-wide bypasses (`updatedPermissions`).
            keeps: (event.kind == HookKind::Permission && picked >= steery_sdk::KEEPS)
                .then(Vec::new),
            room: (words && says.contains(&Says::Context)).then_some(ROOM),
        })
        .collect()
}

/// The moment a hook's document says, or none for an event Steery is not hooked on, a
/// document that names no conversation, a hook Cursor runs, or the end of an agent Claude
/// Code runs for itself. `store` holds Claude Code's conversations; `picked` is the protocol.
pub fn read(store: &Store, read: HookRead, picked: u32) -> Result<HookMoment, Error> {
    let document = parse(&read.document)?;
    Ok(HookMoment {
        moment: (!cursors(&document, &read.env))
            .then(|| moment(store, &read.event, &document, picked))
            .flatten(),
    })
}

/// Cursor runs this hook, not Claude Code: its conversation is none of Claude Code's.
fn cursors(document: &Value, env: &BTreeMap<String, String>) -> bool {
    document.get("cursor_version").is_some() || env.contains_key(CURSOR)
}

fn moment(store: &Store, name: &str, document: &Value, picked: u32) -> Option<Moment> {
    let (event, _) = declared(picked).find(|(event, _)| event.name == name)?;
    // Claude Code ends its own agents through `SubagentStop` too (prompt suggestions,
    // `/btw`), with the session's own agent name or an empty `agent_type`: no sub-agent the
    // conversation started.
    if event.kind == HookKind::SubAgentEnd && text(document, "agent_type").is_none() {
        return None;
    }
    let words = steery_driver_common::program::words(picked);
    let external_id = text(document, "session_id")?.to_owned();
    let tool_input = || document.get("tool_input").cloned().unwrap_or(Value::Null);
    let call = match (event.kind, text(document, "tool_name")) {
        (HookKind::BeforeCall | HookKind::AfterCall, Some(tool)) => {
            text(document, "tool_use_id").map(|id| crate::calls::call(id, tool, tool_input()))
        }
        // Claude Code hands `PermissionRequest` the tool and its input but no `tool_use_id`
        // (https://code.claude.com/docs/en/hooks, "PermissionRequest input"): the call is
        // still the one a person decides on, under no id.
        (HookKind::Permission, Some(tool)) => Some(crate::calls::call(
            text(document, "tool_use_id").unwrap_or_default(),
            tool,
            tool_input(),
        )),
        _ => None,
    };
    let at_end = matches!(event.kind, HookKind::TurnEnd | HookKind::SubAgentEnd);
    let failed = name == "StopFailure";
    Some(Moment {
        event: name.to_owned(),
        sub_agent: text(document, "agent_id").map(str::to_owned),
        // Claude Code's documents carry no time: the runtime places it when it arrives.
        at: None,
        cwd: document
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| cwd.starts_with('/') && !cwd.chars().any(char::is_control))
            .map(PathBuf::from),
        // Claude Code files every transcript under its own root.
        transcript: None,
        call,
        ok: match name {
            "PostToolUse" => Some(true),
            "PostToolUseFailure" => Some(false),
            _ => None,
        },
        outcome: match name {
            "Stop" => Some(TurnState::Finished),
            "StopFailure" => Some(TurnState::Failed),
            _ => None,
        },
        continued: at_end
            && document.get("stop_hook_active").and_then(Value::as_bool) == Some(true),
        // `prompt_input_exit` is `/exit`, `/quit`, Ctrl+C and Ctrl+D at the prompt, `clear`
        // is `/clear`; `other` (signals, a lost terminal, `-p` runs) and `resume` are not
        // the person leaving.
        person_exited: event.kind == HookKind::SessionEnd
            && matches!(
                document.get("reason").and_then(Value::as_str),
                Some("prompt_input_exit" | "clear")
            ),
        prompt: (event.kind == HookKind::Prompt)
            .then(|| document.get("prompt").and_then(Value::as_str))
            .flatten()
            .filter(|prompt| !words || persons(document, prompt))
            .map(str::to_owned),
        // Claude Code names no parent at a fork's start: the fork's own transcript, which
        // opens with its parent's records, does.
        forked_from: (words
            && event.kind == HookKind::SessionStart
            && text(document, "source") == Some("fork"))
        .then(|| store.session(&external_id).ok()?.parent)
        .flatten(),
        // No document carries the window; the conversation's own transcript, which the
        // document names, says how full it is, read on the moments a person is shown: a
        // start, a model change, a prompt for them, a turn's end. A sub-agent's document
        // names its lead's transcript: none.
        context_left: (matches!(
            event.kind,
            HookKind::SessionStart
                | HookKind::Changed
                | HookKind::Permission
                | HookKind::Notification
                | HookKind::TurnEnd
        ) && text(document, "agent_id").is_none())
        .then(|| text(document, "transcript_path"))
        .flatten()
        .map(Path::new)
        .filter(|transcript| transcript.is_absolute())
        .and_then(|transcript| store.now(transcript).context_left),
        model: match name {
            "SessionStart" => text(document, "model"),
            "PostModelSwitch" => text(document, "to_model"),
            _ => None,
        }
        .map(str::to_owned),
        // Claude Code says the effort in effect on the moments a turn or a call fires.
        thinking: document
            .pointer("/effort/level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|level| !level.is_empty())
            .map(str::to_owned),
        failure: failed.then(|| failure(document)),
        suggestions: if event.kind == HookKind::Permission {
            document
                .get("permission_suggestions")
                .and_then(Value::as_array)
                .map(|offered| offered.iter().map(suggestion).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        },
        external_id,
    })
}

/// Whether a prompt's words are its person's or Steery's, and not a report or a wakeup that
/// Claude Code posts as a prompt of its own: a background agent's or shell's report as it
/// ends (a `<task-notification>`), or a prompt whose `source` says Claude Code gave it to
/// itself. Claude Code's hook input schema (2.1.325) names `source`: `user`, `sdk` (a `-p`
/// run, Steery's turns among them), `system` (another session's message, which Steery's
/// own words through a live session's inbox are, beside task notifications),
/// `loop_wakeup`, `schedule_wakeup` and `poll_event`; 2.1.325 fills it only for
/// `poll_event`.
fn persons(document: &Value, prompt: &str) -> bool {
    !prompt.trim_start().starts_with("<task-notification>")
        && !matches!(
            text(document, "source"),
            Some("loop_wakeup" | "schedule_wakeup" | "poll_event")
        )
}

/// Why a turn ended at `StopFailure`: Claude Code's code for the API error (`error`), its
/// words as the conversation shows them (`last_assistant_message`, the API error itself
/// here), else its details (`error_details`). Every such failure is the model service's;
/// the document names no status, model or time the service takes requests again.
pub(crate) fn failure(document: &Value) -> Failure {
    let code = text(document, "error");
    let line = ["last_assistant_message", "error_details", "error"]
        .into_iter()
        .find_map(|field| text(document, field))
        .map(crate::events::one_line)
        .unwrap_or_default();
    Failure {
        kind: if crate::events::context_full(None, &line) {
            FailureKind::ContextFull
        } else {
            crate::events::failure_kind(None, code)
        },
        line,
        service: true,
        http_status: None,
        code: code.map(str::to_owned),
        retry_at: None,
        provider: None,
        model: None,
        thinking: None,
    }
}

/// One of Claude Code's `permission_suggestions` as a person reads it, kept at its index
/// so `always: {suggestion: n}` passes back the entry Claude Code wrote. Every shape it
/// declares is named; one it grows later is offered by its type, never dropped.
fn suggestion(update: &Value) -> Suggestion {
    let about = match text(update, "destination") {
        Some("session") => "this conversation",
        Some("projectSettings") => "this project, for everyone",
        Some("localSettings") => "this project, for you",
        Some("userSettings") => "everywhere, from now on",
        _ => "as Claude Code keeps it",
    };
    let kind = text(update, "type").unwrap_or("unnamed");
    let label = match kind {
        "addRules" | "replaceRules" => {
            let rules: Vec<String> = update
                .get("rules")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .map(
                    |rule| match (text(rule, "toolName"), text(rule, "ruleContent")) {
                        (Some(tool), Some(content)) => format!("`{tool}({content})`"),
                        (Some(tool), None) => format!("`{tool}`"),
                        _ => "an unnamed rule".to_owned(),
                    },
                )
                .collect();
            match rules.is_empty() {
                true => "Always allow what Claude Code offered".to_owned(),
                false => format!("Always {}", rules.join(", ")),
            }
        }
        "setMode" => format!("Switch to `{}`", text(update, "mode").unwrap_or("—")),
        "addDirectories" => "Add the directories it named".to_owned(),
        other => format!("`{other}`, as Claude Code offered it"),
    };
    Suggestion {
        label,
        about: about.to_owned(),
    }
}

/// What Steery decided, printed as Claude Code parses it on this event: a paragraph as
/// `additionalContext`, which at a `Stop` or `SubagentStop` makes it go on, or at a
/// `PreCompact` as the plain output it reads as its instructions for the summary; a
/// decision as `PreToolUse`'s `permissionDecision` or `PermissionRequest`'s `decision`; and
/// the lead, appended to `CLAUDE_ENV_FILE` where Claude Code named one. A hook Cursor runs
/// is answered nothing. Always exit 0: a hook that fails is one Claude Code reports to its
/// person.
pub fn answer(answer: HookAnswer) -> Result<HookAnswered, Error> {
    let HookAnswer {
        event: name,
        document,
        env,
        answer: Answer {
            say,
            decision,
            lead,
        },
    } = answer;
    let event = event(&name)
        .ok_or_else(|| Error::invalid(format!("Steery has no hook on Claude Code's {name}")))?;
    let document = parse(&document)?;
    if cursors(&document, &env) {
        return Ok(HookAnswered {
            stdout: String::new(),
            exit_code: 0,
            append: None,
        });
    }
    let output = match (event.kind, decision) {
        (_, None) => say.map(|say| context(event, say)).transpose()?,
        (HookKind::BeforeCall, Some(decision)) => {
            Some(before_call(decision, say, &document)?.to_string())
        }
        (HookKind::Permission, Some(decision)) => {
            if say.is_some() {
                return Err(Error::invalid(
                    "Claude Code does not read a paragraph at PermissionRequest",
                ));
            }
            Some(permission(decision, &document)?.to_string())
        }
        (_, Some(_)) => {
            return Err(Error::invalid(format!(
                "Claude Code does not read a decision at {name}"
            )));
        }
    };
    // Claude Code names the file only to a `SessionStart` hook; a lead anywhere else has
    // nowhere to go and leaves the processes unled, never the hook failed.
    let append = match (lead, env.get(ENV_FILE)) {
        (Some(lead), Some(file)) => Some(Append {
            path: PathBuf::from(file),
            text: exported(&lead)?,
        }),
        _ => None,
    };
    Ok(HookAnswered {
        stdout: output.unwrap_or_default(),
        exit_code: 0,
        append,
    })
}

/// A paragraph for the agent, where this event's hook can give one. At a `Stop` or
/// `SubagentStop`, `additionalContext` keeps the turn going as hook feedback, not as a hook
/// error, with the same loop guard as a block (`stop_hook_active`; Claude Code 2.1.163).
fn context(event: &Event, say: String) -> Result<String, Error> {
    if event.says.is_empty() {
        return Err(Error::invalid(format!(
            "Claude Code does not read a paragraph at {}",
            event.name
        )));
    }
    Ok(match event.kind {
        HookKind::Compacting => say,
        _ => json!({"hookSpecificOutput": {
            "hookEventName": event.name,
            "additionalContext": say,
        }})
        .to_string(),
    })
}

/// `PreToolUse`'s decision: the call runs without Claude Code asking, or is blocked, the
/// reason being what the model reads. A paragraph beside it (a person's words on an
/// approved plan) is context, not a reason. Claude Code applies no standing permission
/// from this moment. An allow of `ExitPlanMode`, a plan waiting for its person's yes,
/// carries the call's own input back as `updatedInput`: on an allow alone Claude Code
/// still waits on its person (https://code.claude.com/docs/en/hooks, "Allow with
/// updatedInput").
fn before_call(decision: Decision, say: Option<String>, document: &Value) -> Result<Value, Error> {
    let (verdict, reason) = match decision {
        Decision::Allow {
            reason,
            always: None,
        } => ("allow", reason),
        Decision::Allow {
            always: Some(_), ..
        } => {
            return Err(Error::invalid(
                "Claude Code does not keep a permission from PreToolUse",
            ));
        }
        Decision::Deny { reason } => ("deny", reason),
    };
    let mut output = json!({
        "hookEventName": "PreToolUse",
        "permissionDecision": verdict,
        "permissionDecisionReason": reason,
    });
    if verdict == "allow"
        && text(document, "tool_name") == Some("ExitPlanMode")
        && let Some(input) = document.get("tool_input").filter(|input| input.is_object())
    {
        output["updatedInput"] = input.clone();
    }
    if let Some(say) = say {
        output["additionalContext"] = json!(say);
    }
    Ok(json!({"hookSpecificOutput": output}))
}

/// `PermissionRequest`'s decision. An allow may stand from now on: one of the
/// `permission_suggestions` Claude Code offered, passed back exactly as it wrote it; every
/// call of this tool; or every call at all — the last two kept to this conversation.
/// Claude Code's allow carries no message, so the reason is not printed; a deny's is.
fn permission(decision: Decision, document: &Value) -> Result<Value, Error> {
    let decision = match decision {
        Decision::Allow { always, .. } => {
            let mut decision = json!({"behavior": "allow"});
            if let Some(always) = always {
                decision["updatedPermissions"] = json!([standing(always, document)?]);
            }
            decision
        }
        Decision::Deny { reason } => json!({"behavior": "deny", "message": reason}),
    };
    Ok(json!({"hookSpecificOutput": {
        "hookEventName": "PermissionRequest",
        "decision": decision,
    }}))
}

/// The permission update an allow stands for.
fn standing(always: Always, document: &Value) -> Result<Value, Error> {
    Ok(match always {
        Always::Suggestion(index) => document
            .get("permission_suggestions")
            .and_then(Value::as_array)
            .and_then(|offered| offered.get(index as usize))
            .cloned()
            .ok_or_else(|| Error::invalid(format!("Claude Code offered no suggestion {index}")))?,
        Always::Tool => {
            let tool = text(document, "tool_name")
                .ok_or_else(|| Error::invalid("the document names no tool"))?;
            json!({
                "type": "addRules",
                "rules": [{"toolName": tool}],
                "behavior": "allow",
                "destination": "session",
            })
        }
        Always::Everything => json!({
            "type": "setMode",
            "mode": "bypassPermissions",
            "destination": "session",
        }),
    })
}

/// The line that names a lead for every later process, quoted for the shell that sources
/// it: a harness id and a conversation id, neither able to break out of the quotes.
fn exported(lead: &str) -> Result<String, Error> {
    let named = lead.split_once(':').is_some_and(|(harness, external_id)| {
        !harness.is_empty()
            && harness
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            && !external_id.is_empty()
            && external_id.len() <= 128
            && !external_id.starts_with('.')
            && external_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    });
    if !named {
        return Err(Error::invalid(format!(
            "this lead cannot be exported: {lead:?}"
        )));
    }
    Ok(format!("export {LEAD}='{lead}'\n"))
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use steery_sdk::wire::harness::FailureKind;

    fn read_one(event: &str, document: Value, env: &[(&str, &str)]) -> Option<Moment> {
        read_at(event, document, env, steery_sdk::WORDS)
    }

    fn read_at(event: &str, document: Value, env: &[(&str, &str)], picked: u32) -> Option<Moment> {
        read(
            &Store::new(PathBuf::from("/nowhere")),
            HookRead {
                event: event.to_owned(),
                document: document.to_string(),
                env: env
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            },
            picked,
        )
        .expect("JSON")
        .moment
    }

    fn printed(event: &str, document: Value, answer: Answer) -> Value {
        let answered = super::answer(HookAnswer {
            event: event.to_owned(),
            document: document.to_string(),
            env: BTreeMap::new(),
            answer,
        })
        .expect("an answer Claude Code reads");
        assert_eq!(answered.exit_code, 0);
        serde_json::from_str(&answered.stdout).expect("JSON")
    }

    fn say(line: &str) -> Answer {
        Answer {
            say: Some(line.to_owned()),
            ..Answer::default()
        }
    }

    fn decide(decision: Decision) -> Answer {
        Answer {
            decision: Some(decision),
            ..Answer::default()
        }
    }

    /// A person's own exit at the prompt parks a conversation; a signal, a lost terminal, a
    /// run nobody sat at and a switch to another conversation do not.
    #[test]
    fn only_a_persons_own_exit_parks_a_conversation() {
        let ended = |event: &str, reason: &str| {
            read_one(event, json!({"session_id": "s1", "reason": reason}), &[])
                .expect("a moment")
                .person_exited
        };
        for reason in ["prompt_input_exit", "clear"] {
            assert!(ended("SessionEnd", reason), "{reason}");
        }
        for reason in ["other", "resume", "logout"] {
            assert!(!ended("SessionEnd", reason), "{reason}");
        }
        assert!(!ended("Stop", "prompt_input_exit"));
    }

    #[test]
    fn a_sub_agents_moment_names_it() {
        let native = json!({
            "session_id": "conversation-1",
            "agent_id": "agent-7",
            "cwd": "/tmp",
            "hook_event_name": "UserPromptSubmit",
        });
        let moment = read_one("UserPromptSubmit", native, &[]).expect("a moment");
        assert_eq!(moment.external_id, "conversation-1");
        assert_eq!(moment.sub_agent.as_deref(), Some("agent-7"));

        let plain = json!({"session_id": "child-1", "agent_id": ""});
        let child = read_one("PreToolUse", plain, &[]).expect("a moment");
        assert_eq!(child.sub_agent, None);
    }

    #[test]
    fn a_hook_names_the_call_that_came_back() {
        let claude = json!({
            "session_id": "s1",
            "hook_event_name": "PostToolUseFailure",
            "tool_name": "Bash",
            "tool_input": {"command": "false"},
            "tool_use_id": "toolu_01ALePGEyBFcijva9u9iQ2a7",
            "error": "exit 1",
            "is_interrupt": false,
        });
        let moment = read_one("PostToolUseFailure", claude, &[]).expect("a moment");
        assert_eq!(moment.ok, Some(false));
        let call = moment.call.expect("the call that came back");
        assert_eq!(call.id, "toolu_01ALePGEyBFcijva9u9iQ2a7");
        assert_eq!(call.tool, "Bash");
        assert_eq!(call.input, json!({"command": "false"}));
    }

    #[test]
    fn a_hook_names_the_call_the_harness_is_about_to_make() {
        let document = json!({
            "session_id": "s1",
            "tool_name": "Bash",
            "tool_use_id": "toolu_1",
            "tool_input": {"command": "cargo test\ncargo build", "description": "Test"},
        });
        let moment = read_one("PreToolUse", document.clone(), &[]).expect("a moment");
        assert_eq!(moment.call.map(|call| call.tool).as_deref(), Some("Bash"));
        assert!(
            read_one("Stop", document, &[])
                .expect("a moment")
                .call
                .is_none(),
            "a turn's end names no call"
        );
        assert!(
            read_one("PreToolUse", json!({"session_id": "s1"}), &[])
                .expect("a moment")
                .call
                .is_none(),
            "a document naming no tool names no call"
        );
    }

    #[test]
    fn a_turns_end_says_how_it_ended_and_whether_a_hook_kept_it_going() {
        let ended = read_one(
            "Stop",
            json!({"session_id": "s1", "stop_hook_active": true}),
            &[],
        )
        .expect("a moment");
        assert_eq!(ended.outcome, Some(TurnState::Finished));
        assert!(ended.continued);
        // As Claude Code 2.1.304 handed it, signed out.
        let failed = read_one(
            "StopFailure",
            json!({"session_id": "s1", "prompt_id": "p1", "effort": {"level": "low"},
                "hook_event_name": "StopFailure", "error": "authentication_failed",
                "last_assistant_message": "Failed to authenticate: OAuth session expired and could not be refreshed"}),
            &[],
        )
        .expect("a moment");
        assert_eq!(failed.outcome, Some(TurnState::Failed));
        assert!(!failed.continued);
        assert_eq!(failed.thinking.as_deref(), Some("low"));
        let failure = failed.failure.expect("why it failed");
        assert_eq!(failure.kind, FailureKind::SignIn);
        assert_eq!(failure.code.as_deref(), Some("authentication_failed"));
        assert_eq!(
            failure.line,
            "Failed to authenticate: OAuth session expired and could not be refreshed"
        );
        let limited = read_one(
            "StopFailure",
            json!({"session_id": "s1", "error": "overloaded", "error_details": "529 Overloaded"}),
            &[],
        )
        .expect("a moment");
        let failure = limited.failure.expect("why it failed");
        assert_eq!(
            (failure.kind, failure.line.as_str()),
            (FailureKind::RateLimit, "529 Overloaded")
        );
        assert!(
            ended.failure.is_none(),
            "a turn that finished has no failure"
        );
        let opened = read_one(
            "SessionStart",
            json!({"session_id": "s1", "source": "startup", "model": "claude-sonnet-5-5"}),
            &[],
        )
        .expect("a moment");
        assert_eq!(opened.model.as_deref(), Some("claude-sonnet-5-5"));
        let switched = read_one(
            "PostModelSwitch",
            json!({"session_id": "s1", "from_model": "claude-sonnet-5-5", "to_model": "claude-opus-5-5", "source": "command"}),
            &[],
        )
        .expect("a moment");
        assert_eq!(switched.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(switched.outcome, None);
    }

    /// From protocol 17 a sub-agent's end and a compaction are moments; Claude Code's own
    /// agents' ends are not. A prompt that a background task's report or a wakeup posts is
    /// nobody's instruction: it carries no words.
    #[test]
    fn a_document_that_is_no_moment_steery_carries_reads_as_none() {
        let compacting =
            json!({"session_id": "s1", "trigger": "auto", "custom_instructions": null});
        assert!(read_at("PreCompact", compacting.clone(), &[], steery_sdk::BARE).is_none());
        assert_eq!(
            read_one("PreCompact", compacting, &[])
                .expect("a moment")
                .event,
            "PreCompact"
        );
        let ended = |agent_type: &str| {
            read_one(
                "SubagentStop",
                json!({"session_id": "s1", "agent_id": "a7", "agent_type": agent_type,
                    "stop_hook_active": true, "last_assistant_message": "done"}),
                &[],
            )
        };
        let sub = ended("Explore").expect("a sub-agent's end");
        assert_eq!(
            (sub.sub_agent.as_deref(), sub.continued),
            (Some("a7"), true)
        );
        assert!(ended("").is_none(), "an agent Claude Code runs for itself");
        let prompt = |words: &str, source: Option<&str>, picked: u32| {
            let mut document = json!({"session_id": "s1", "prompt": words});
            if let Some(source) = source {
                document["source"] = json!(source);
            }
            read_at("UserPromptSubmit", document, &[], picked)
                .expect("a prompt")
                .prompt
        };
        let report = "<task-notification>\n<task-id>a77006</task-id>\n<status>completed</status>\n</task-notification>";
        assert_eq!(prompt(report, None, steery_sdk::WORDS), None);
        assert_eq!(
            prompt("/loop tick", Some("loop_wakeup"), steery_sdk::WORDS),
            None
        );
        assert_eq!(
            prompt("Fix it", Some("user"), steery_sdk::WORDS).as_deref(),
            Some("Fix it")
        );
        assert_eq!(
            prompt("Fix it", None, steery_sdk::WORDS).as_deref(),
            Some("Fix it")
        );
        assert_eq!(
            prompt(report, None, steery_sdk::BARE).as_deref(),
            Some(report)
        );
        assert!(read_one("Stop", json!({"cwd": "/tmp"}), &[]).is_none());
        assert!(
            read(
                &Store::new(PathBuf::from("/nowhere")),
                HookRead {
                    event: "Stop".into(),
                    document: "not json".into(),
                    env: BTreeMap::new(),
                },
                steery_sdk::WORDS,
            )
            .is_err()
        );
    }

    /// Every paragraph goes as `additionalContext`, a turn's or a sub-agent's end's too,
    /// which keeps it going as feedback; a compaction's is the plain text Claude Code reads
    /// as its instructions for the summary.
    #[test]
    fn a_harness_is_handed_the_paragraph_in_the_document_it_parses() {
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "PostToolUse",
            "PostToolUseFailure",
            "SubagentStart",
            "Stop",
            "SubagentStop",
        ] {
            let document = printed(event, json!({"session_id": "s1"}), say("Steery: hi"));
            assert_eq!(
                document,
                json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": "Steery: hi"}})
            );
        }
        let summary = super::answer(HookAnswer {
            event: "PreCompact".into(),
            document: json!({"session_id": "s1"}).to_string(),
            env: BTreeMap::new(),
            answer: say("Keep in the summary: this session's harness and external_id."),
        })
        .unwrap();
        assert_eq!(
            summary.stdout,
            "Keep in the summary: this session's harness and external_id."
        );
    }

    /// A moment that reads nothing back is told nothing, and an empty answer prints nothing.
    #[test]
    fn a_moment_that_reads_nothing_back_is_told_nothing() {
        for event in [
            "SessionEnd",
            "Notification",
            "StopFailure",
            "PermissionRequest",
        ] {
            assert!(
                super::answer(HookAnswer {
                    event: event.into(),
                    document: "{}".into(),
                    env: BTreeMap::new(),
                    answer: say("x"),
                })
                .is_err(),
                "{event}"
            );
        }
        let quiet = super::answer(HookAnswer {
            event: "Stop".into(),
            document: "{}".into(),
            env: BTreeMap::new(),
            answer: Answer::default(),
        })
        .unwrap();
        assert_eq!(quiet.stdout, "");
        assert_eq!(quiet.append, None);
    }

    #[test]
    fn a_tool_call_that_needs_a_decision_is_answered_in_claude_codes_shape() {
        // As Claude Code documents it: the tool and its input, no `tool_use_id`.
        let event = json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "abc",
            "tool_name": "Bash",
            "tool_input": {"command": "cargo check"},
        });
        let asked = read_one("PermissionRequest", event.clone(), &[])
            .and_then(|moment| moment.call)
            .expect("the call a person decides on");
        assert_eq!(
            (asked.id.as_str(), asked.tool.as_str(), &asked.input),
            ("", "Bash", &json!({"command": "cargo check"}))
        );
        let run = printed(
            "PermissionRequest",
            event.clone(),
            decide(Decision::Allow {
                reason: "go".into(),
                always: None,
            }),
        );
        assert_eq!(
            run["hookSpecificOutput"]["decision"],
            json!({"behavior": "allow"})
        );
        let stop = printed(
            "PermissionRequest",
            event,
            decide(Decision::Deny {
                reason: "that would wipe the cache".into(),
            }),
        );
        assert_eq!(
            stop["hookSpecificOutput"]["decision"],
            json!({"behavior": "deny", "message": "that would wipe the cache"})
        );
    }

    /// The narrow scopes are Claude Code's own suggestions, passed back untouched; the two
    /// wide ones reach no further than the conversation.
    #[test]
    fn a_yes_can_be_made_to_stand_for_more_than_one_call() {
        let suggestion = json!({
            "type": "addRules",
            "rules": [{"toolName": "Bash", "ruleContent": "cargo check:*"}],
            "behavior": "allow",
            "destination": "localSettings",
        });
        let event = json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "abc",
            "tool_name": "Bash",
            "tool_input": {"command": "cargo check"},
            "permission_suggestions": [suggestion],
        });
        let moment = read_one("PermissionRequest", event.clone(), &[]).expect("a moment");
        assert_eq!(
            moment.suggestions,
            vec![Suggestion {
                label: "Always `Bash(cargo check:*)`".into(),
                about: "this project, for you".into(),
            }],
            "Claude Code's own rule, as a person reads it"
        );
        let allow = |always| {
            printed(
                "PermissionRequest",
                event.clone(),
                decide(Decision::Allow {
                    reason: "go".into(),
                    always: Some(always),
                }),
            )["hookSpecificOutput"]["decision"]["updatedPermissions"]
                .clone()
        };
        assert_eq!(allow(Always::Suggestion(0)), json!([suggestion]));
        let tool = allow(Always::Tool);
        assert_eq!(tool[0]["rules"], json!([{"toolName": "Bash"}]));
        assert_eq!(tool[0]["destination"], "session");
        let everything = allow(Always::Everything);
        assert_eq!(everything[0]["type"], "setMode");
        assert_eq!(everything[0]["destination"], "session");
        assert!(
            super::answer(HookAnswer {
                event: "PermissionRequest".into(),
                document: event.to_string(),
                env: BTreeMap::new(),
                answer: decide(Decision::Allow {
                    reason: "go".into(),
                    always: Some(Always::Suggestion(1)),
                }),
            })
            .is_err(),
            "a suggestion Claude Code never offered"
        );
    }

    /// A shape Claude Code grows later is still offered, by its type, at its own index,
    /// and passed back whole: an option a person cannot read is still one it put on the
    /// table.
    #[test]
    fn a_suggestion_of_a_shape_not_yet_known_is_still_offered_and_passed_back_whole() {
        let strange = json!({"type": "somethingNew", "destination": "session"});
        let event = json!({
            "session_id": "abc",
            "tool_name": "Bash",
            "tool_use_id": "toolu_1",
            "tool_input": {"command": "ls"},
            "permission_suggestions": [strange],
        });
        let moment = read_one("PermissionRequest", event.clone(), &[]).expect("a moment");
        assert_eq!(
            moment.suggestions,
            vec![Suggestion {
                label: "`somethingNew`, as Claude Code offered it".into(),
                about: "this conversation".into(),
            }]
        );
        let taken = printed(
            "PermissionRequest",
            event,
            decide(Decision::Allow {
                reason: "go".into(),
                always: Some(Always::Suggestion(0)),
            }),
        );
        assert_eq!(
            taken["hookSpecificOutput"]["decision"]["updatedPermissions"],
            json!([strange])
        );
    }

    #[test]
    fn a_question_or_plan_is_answered_before_the_tool_runs() {
        let answered = printed(
            "PreToolUse",
            json!({"session_id": "s1", "tool_name": "AskUserQuestion"}),
            decide(Decision::Deny {
                reason: "Their answer: blue".into(),
            }),
        );
        let out = &answered["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "deny");
        assert_eq!(out["permissionDecisionReason"], "Their answer: blue");
        assert!(out["additionalContext"].is_null());

        let approved = printed(
            "PreToolUse",
            json!({"session_id": "s1", "tool_name": "ExitPlanMode", "tool_input": {"plan": "1. Ship"}}),
            Answer {
                say: Some("They said: ship it".into()),
                decision: Some(Decision::Allow {
                    reason: "A person approved this plan in Steery.".into(),
                    always: None,
                }),
                lead: None,
            },
        );
        let out = &approved["hookSpecificOutput"];
        assert_eq!(out["hookEventName"], "PreToolUse");
        assert_eq!(out["permissionDecision"], "allow");
        assert_eq!(out["additionalContext"], "They said: ship it");
        assert_eq!(
            out["updatedInput"],
            json!({"plan": "1. Ship"}),
            "the plan, so Claude Code asks nobody"
        );
    }

    /// Claude Code's shell sources what a start hook appends to `CLAUDE_ENV_FILE` before
    /// every command the agent runs, so those processes inherit their lead.
    #[test]
    fn a_start_names_the_conversation_its_processes_lead() {
        let lead = |value: &str, env: &[(&str, &str)]| {
            super::answer(HookAnswer {
                event: "SessionStart".into(),
                document: json!({"session_id": "s1"}).to_string(),
                env: env
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                answer: Answer {
                    lead: Some(value.to_owned()),
                    ..Answer::default()
                },
            })
        };
        let answered = lead("claude-code:s1", &[(ENV_FILE, "/tmp/env")]).unwrap();
        assert_eq!(answered.stdout, "");
        assert_eq!(
            answered.append,
            Some(Append {
                path: "/tmp/env".into(),
                text: "export STEERY_LEAD='claude-code:s1'\n".into(),
            })
        );
        assert_eq!(lead("claude-code:s1", &[]).unwrap().append, None);
        assert!(lead("claude-code:s1'; rm -rf ~", &[(ENV_FILE, "/tmp/env")]).is_err());
    }

    /// From protocol 17 every hook that says a paragraph says how much of it Claude Code
    /// keeps whole, none says `notice`, and a sub-agent's end and a compaction are hooked;
    /// a driver on 16 declares what it did.
    #[test]
    fn every_hook_is_a_command_with_a_bound() {
        let table = table(steery_sdk::WORDS);
        assert_eq!(table.len(), EVENTS.len());
        for hook in &table {
            assert_eq!(hook.via, Via::Command);
            assert!(hook.waits.is_some_and(|waits| waits > 0), "{}", hook.event);
            assert!(!hook.says.contains(&Says::Notice), "{}", hook.event);
            let room = hook.says.contains(&Says::Context).then_some(10_000);
            assert_eq!(hook.room, room, "{}", hook.event);
        }
        for asks in ["PreToolUse", "PermissionRequest"] {
            let hook = table.iter().find(|hook| hook.event == asks).unwrap();
            assert_eq!(hook.waits, Some(ASKS_WAITS));
        }
        let kind = |event: &str| {
            table
                .iter()
                .find(|hook| hook.event == event)
                .map(|hook| hook.kind)
        };
        assert_eq!(kind("SubagentStop"), Some(HookKind::SubAgentEnd));
        assert_eq!(kind("PreCompact"), Some(HookKind::Compacting));
        let old = super::table(steery_sdk::BARE);
        assert_eq!(old.len(), EVENTS.len() - 2);
        assert!(old.iter().all(|hook| hook.room.is_none()));
        assert!(
            old.iter()
                .all(|hook| !matches!(hook.kind, HookKind::SubAgentEnd | HookKind::Compacting))
        );
        let said = |event: &str| {
            old.iter()
                .find(|hook| hook.event == event)
                .unwrap()
                .says
                .clone()
        };
        assert_eq!(
            said("PostToolUse"),
            [Says::Notice, Says::Calls, Says::Working]
        );
    }
}
