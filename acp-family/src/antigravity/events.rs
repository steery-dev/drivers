//! One Antigravity transcript, `brain/<id>/.system_generated/logs/transcript_full.jsonl`,
//! read as Steery's events. Each line is one step of the conversation, written once it is
//! done and never again: `step_index`, `source` (`USER_EXPLICIT`, `MODEL`, `SYSTEM`,
//! `SYSTEM_SDK`), `type`, `status`, `created_at` (whole seconds), and the step's own
//! fields:
//!
//! - `USER_INPUT`: `content`, the person's prompt inside `<USER_REQUEST>`, then metadata.
//! - `PLANNER_RESPONSE`: the model's `thinking`, its `content` and `tool_calls`
//!   (`[{name, args}]`, no ids), and `input_tokens` (fresh input, excluding
//!   `cache_read_tokens`), `cache_read_tokens` and `output_tokens`.
//! - `GENERIC`: a call's result, one step per call in the order the response named them;
//!   `status` `ERROR` with its `error` where the call failed.
//! - `ERROR_MESSAGE`: the model service's `error`, once per attempt the harness went on
//!   from. The error that ended a turn is a step only in the step database
//!   ([`super::steps`]): a step the transcript skips is read there, as is an error after
//!   its newest step.
//! - `SYSTEM_MESSAGE`: what a hook, a sub-agent or Antigravity itself put in the context.
//!
//! The file appends in place as a conversation goes on, a resume too. The transcript gives
//! a call no id, and a hook's `toolCall.id` is not in it; both name the step of the
//! call's result (the hook's `stepIdx`), so that step's index is the call's id.
//!
//! No step says that a turn ended: a response without calls may be followed by a `Stop`
//! hook's `continue` and another response, and the terminal holds the conversation open
//! between a person's prompts. A turn ends where the next prompt begins; where
//! Antigravity no longer runs the conversation ([`super::store`]), with its newest step;
//! and where its newest step is an answer or an error and the file stood still for
//! [`SETTLE`] since.

use std::collections::HashMap;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use steery_driver_common::lines::{self, BATCH, Line, RECORD};
use steery_driver_common::wire;
use steery_sdk::wire::harness::{
    Call, Count, Event, Events, Failure, FailureKind, Group, TurnState, Voice,
};
use steery_sdk::Error;

/// How long the file stands still after an answer, in a conversation Antigravity still
/// runs, before that answer is its turn's end.
pub const SETTLE: Duration = Duration::from_secs(60);

/// The tool that starts a sub-agent.
pub(super) const INVOKE_SUBAGENT: &str = "invoke_subagent";
/// The tool that calls an MCP server's tool that was not loaded up front.
const CALL_MCP_TOOL: &str = "call_mcp_tool";

/// Cursor format version. Bump when cursor state or emitted event semantics change
/// (`PROTOCOL.md` §4.1 `sessions/read`).
const CURSOR_VERSION: u8 = 2;

/// Maximum UTF-8 bytes kept for any single string value inside a pending `Call.input`
/// serialized into `Cursor.st.calls`.
const CURSOR_CALL_STR_MAX: usize = 512;
/// Maximum entries kept per JSON array or object inside a pending `Call.input`.
const CURSOR_CALL_COLLECTION_MAX: usize = 16;
/// Maximum nesting depth kept inside a pending `Call.input`.
const CURSOR_CALL_DEPTH_MAX: usize = 4;
/// Maximum serialized JSON bytes kept for a single pending `Call.input` in `Cursor.st.calls`.
const CURSOR_CALL_INPUT_MAX: usize = 2048;
/// Maximum total serialized JSON bytes across all pending `Call.input` payloads in one cursor.
const CURSOR_CALLS_INPUT_TOTAL: usize = 8192;

/// Where a read stands: the file it was, by device and inode, the offset after the last
/// whole line read, and what the lines so far carry on.
#[derive(Serialize, Deserialize)]
struct Cursor {
    v: u8,
    dev: u64,
    ino: u64,
    off: u64,
    #[serde(default)]
    st: State,
}

impl Cursor {
    fn parse(cursor: &str) -> Result<Self, Error> {
        serde_json::from_str::<Self>(cursor)
            .ok()
            .filter(|cursor| cursor.v == CURSOR_VERSION)
            .ok_or_else(|| {
                Error::invalid(format!("this driver did not give the cursor `{cursor}`"))
            })
    }

    fn said(&self) -> String {
        serde_json::to_string(self).expect("a cursor is JSON")
    }
}

/// What the steps read so far carry on to the next.
#[derive(Clone, Default, Serialize, Deserialize)]
struct State {
    /// The turn that began and did not end, by the step that began it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<String>,
    /// The calls of the newest response whose results have not come, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    calls: Vec<Call>,
    /// What the newest step that matters to a turn's end was.
    #[serde(default)]
    last: Last,
    /// When the newest step was written.
    #[serde(default)]
    at: u64,
    /// The index of the newest step read, from the transcript or the step database.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    step: Option<u64>,
}

/// The newest step, as a turn would end with it.
#[derive(Clone, Default, Serialize, Deserialize)]
enum Last {
    /// A response with no calls: the turn finished with it.
    Answer,
    /// The model service's error, the transcript's first line of it.
    Error(String),
    /// The model service's error, as the step database keeps it.
    Failed(Box<Failure>),
    #[default]
    Other,
}

/// How a turn left open at the end of a transcript settles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settle {
    /// No process runs the conversation: any open turn ended with its newest step.
    Ended,
    /// A driven ACP turn is still inside its open prompt: only a new `USER_INPUT` settles an
    /// earlier turn, never a quiet pause while waiting on sub-agents or background tasks.
    Hold,
    /// An interactive window holds the conversation open between prompts: settle an answer or
    /// error once `activity` (the newest write of the conversation or its sub-agents) has
    /// stood still for [`SETTLE`], and never settle mid-step.
    WhenStill { activity: Option<SystemTime> },
    /// A sub-agent under a running lead: never settle mid-step, and settle an answer or error
    /// at once (sub-agents take no `Stop` continue hook, and Steery does not re-read unchanged
    /// files after [`SETTLE`]).
    SubAgent,
}

/// The events of `path` after `cursor`, or of its newest `tail` bytes. `settle` says how a
/// turn left open at the end of the file settles ([`Settle`]). `steps` is the conversation's
/// step database, which holds the errors the transcript leaves out ([`super::steps`]).
pub fn read(
    path: &Path,
    steps: Option<&Path>,
    cursor: Option<&str>,
    tail: Option<u64>,
    settle: Settle,
) -> Result<Events, Error> {
    read_inner(path, steps, cursor, tail, settle, BATCH).map(|(events, _)| events)
}

enum BatchStep {
    Step(Value),
    Other { index: u64, at: u64 },
}

#[cfg(test)]
pub(super) fn read_with_batch(
    path: &Path,
    steps: Option<&Path>,
    cursor: Option<&str>,
    tail: Option<u64>,
    settle: Settle,
    batch_limit: u64,
) -> Result<(Events, usize), Error> {
    read_inner(path, steps, cursor, tail, settle, batch_limit)
}

fn read_inner(
    path: &Path,
    steps: Option<&Path>,
    cursor: Option<&str>,
    tail: Option<u64>,
    settle: Settle,
    batch_limit: u64,
) -> Result<(Events, usize), Error> {
    let unreadable = |e: std::io::Error| {
        steery_driver_common::outcome::unclassified(format!("cannot read {}: {e}", path.display()))
    };
    let open = super::store::open_regular_ro(path).map_err(unreadable)?;
    let meta = open.metadata().map_err(unreadable)?;
    let (dev, ino) = identity(&meta);
    let length = meta.len();
    let mut reset = false;
    let (start, state) = match (tail, cursor) {
        (Some(tail), _) => {
            let from = length.saturating_sub(tail.min(batch_limit));
            (
                lines::first_whole(&open, from, length).map_err(unreadable)?,
                State::default(),
            )
        }
        (None, Some(cursor)) => {
            let cursor = Cursor::parse(cursor)?;
            if cursor.dev == dev && cursor.ino == ino && cursor.off <= length {
                (cursor.off, cursor.st)
            } else {
                reset = true;
                (0, State::default())
            }
        }
        (None, None) => (0, State::default()),
    };
    let mut at = start;
    let mut more = false;
    (&open).seek(SeekFrom::Start(start)).map_err(unreadable)?;
    let total = length - start;
    let mut reader = BufReader::new((&open).take(total));
    let mut line = Vec::new();
    let mut batch = Vec::new();
    let mut timing_indices = Vec::new();
    let mut max_step: Option<u64> = None;
    loop {
        if at - start >= batch_limit {
            more = true;
            break;
        }
        let kind = lines::capped(&mut reader, &mut line, RECORD).map_err(unreadable)?;
        let end = start + lines::consumed(&reader, total);
        match kind {
            Line::Partial => break,
            Line::Long => {}
            Line::Whole => {
                if let Ok(step) = serde_json::from_slice::<Value>(&line)
                    && let Some(index) = step["step_index"].as_u64()
                {
                    max_step = Some(max_step.map_or(index, |max| max.max(index)));
                    match step["type"].as_str().unwrap_or_default() {
                        "GENERIC" if step["source"] == "MODEL" => {
                            timing_indices.push(index);
                            batch.push(BatchStep::Step(step));
                        }
                        "USER_INPUT" | "PLANNER_RESPONSE" | "ERROR_MESSAGE" => {
                            batch.push(BatchStep::Step(step));
                        }
                        _ => {
                            let step_at = step["created_at"].as_str().and_then(millis).unwrap_or(0);
                            batch.push(BatchStep::Other { index, at: step_at });
                        }
                    }
                }
            }
        }
        at = end;
    }
    timing_indices.sort_unstable();
    timing_indices.dedup();
    let ended = !more && at == length;
    let mut fold = Fold {
        state,
        events: Vec::new(),
        steps: super::steps::Reader::new(steps),
        errors: None,
        timings: None,
        timing_indices,
        errors_before: (!ended).then(|| max_step.map_or(0, |max| max.saturating_add(1))),
    };
    for step in &batch {
        fold.batch_step(step);
    }
    if ended && fold.state.open.is_some() && matches!(fold.state.last, Last::Other) {
        fold.errors_after();
    }
    if ended {
        let settled = matches!(
            fold.state.last,
            Last::Answer | Last::Error(_) | Last::Failed(_)
        );
        let should_settle = match settle {
            Settle::Ended => true,
            Settle::Hold => false,
            Settle::SubAgent => settled,
            Settle::WhenStill { activity } => {
                settled
                    && activity
                        .or_else(|| meta.modified().ok())
                        .and_then(|at| SystemTime::now().duration_since(at).ok())
                        .is_some_and(|still| still >= SETTLE)
            }
        };
        if should_settle {
            fold.settle();
        }
    }
    bound_cursor_calls(&mut fold.state.calls);
    #[cfg(test)]
    let opens = fold.steps.open_count();
    #[cfg(not(test))]
    let opens = 0;
    Ok((
        Events {
            cursor: Cursor {
                v: CURSOR_VERSION,
                dev,
                ino,
                off: at,
                st: fold.state,
            }
            .said(),
            events: fold.events,
            more,
            reset,
            whole: start == 0,
            after: None,
        },
        opens,
    ))
}

#[cfg(unix)]
fn identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn identity(_: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// The steps of one read, folded into events.
struct Fold<'a> {
    state: State,
    events: Vec<Event>,
    steps: super::steps::Reader<'a>,
    /// Cached `ERROR_MESSAGE` steps for `(loaded_after, loaded_before)` in this batch.
    errors: Option<(u64, Option<u64>, Vec<super::steps::Errored>)>,
    /// Execution timestamps from `<root>/conversations/<id>.db` for `timing_indices`, loaded
    /// lazily at most once per read batch over the shared `steps` SQLite connection.
    timings: Option<HashMap<u64, super::steps::Timing>>,
    /// Exact `GENERIC` step indices present in this read batch.
    timing_indices: Vec<u64>,
    /// Exclusive upper bound for step-DB error queries on non-final pages (`None` at EOF).
    errors_before: Option<u64>,
}

impl Fold<'_> {
    fn step_timing(&mut self, index: u64) -> Option<super::steps::Timing> {
        let timings = self
            .timings
            .get_or_insert_with(|| self.steps.timings(&self.timing_indices));
        timings.get(&index).copied()
    }

    fn step_errors(&mut self, after: u64, before: Option<u64>) -> Vec<super::steps::Errored> {
        let load_before = match (self.errors_before, before) {
            (Some(limit), Some(b)) => Some(limit.max(b)),
            (Some(limit), None) => Some(limit),
            (None, _) => None,
        };
        let reload = match &self.errors {
            Some((loaded_after, loaded_before, _)) => {
                after < *loaded_after
                    || match (loaded_before, before) {
                        (Some(lb), Some(b)) => b > *lb,
                        (Some(_), None) => true,
                        (None, _) => false,
                    }
            }
            None => true,
        };
        if reload {
            self.errors = Some((
                after,
                load_before,
                self.steps.errors(Some(after), load_before),
            ));
        }
        let Some((_, _, loaded)) = &self.errors else {
            return Vec::new();
        };
        let from = loaded.partition_point(|errored| errored.index <= after);
        let to = match before {
            Some(before) => loaded.partition_point(|errored| errored.index < before),
            None => loaded.len(),
        };
        loaded[from..to].to_vec()
    }

    fn advance_index(&mut self, index: u64, at: u64) {
        if let Some(newest) = self.state.step
            && index > newest + 1
        {
            for errored in self.step_errors(newest, Some(index)) {
                self.errored(errored);
            }
        }
        self.state.step = Some(index);
        self.state.at = at;
    }

    fn batch_step(&mut self, step: &BatchStep) {
        match step {
            BatchStep::Other { index, at } => self.advance_index(*index, *at),
            BatchStep::Step(step) => self.step(step),
        }
    }

    fn step(&mut self, step: &Value) {
        let Some(index) = step["step_index"].as_u64() else {
            return;
        };
        let id = index.to_string();
        let at = step["created_at"].as_str().and_then(millis).unwrap_or(0);
        self.advance_index(index, at);
        match step["type"].as_str().unwrap_or_default() {
            "USER_INPUT" => self.prompt(id, at, step),
            "PLANNER_RESPONSE" => self.response(id, at, step),
            "GENERIC" if step["source"] == "MODEL" => self.result(at, step),
            "ERROR_MESSAGE" => {
                self.begin(&id, at);
                let error = step["error"].as_str().unwrap_or_default();
                self.state.last =
                    Last::Error(wire::first_line(error, wire::TURN_ERROR).unwrap_or_default());
            }
            // What a hook or Antigravity put in the context, and a sub-agent's task.
            _ => {}
        }
    }

    /// The errors right after the newest step, each the step after the one before: one
    /// past a step the transcript has yet to write waits for that step.
    fn errors_after(&mut self) {
        let Some(newest) = self.state.step else {
            return;
        };
        for (next, errored) in (newest + 1..).zip(self.step_errors(newest, None)) {
            if errored.index != next {
                break;
            }
            self.errored(errored);
        }
    }

    /// A model service's error from the step database.
    fn errored(&mut self, errored: super::steps::Errored) {
        let id = errored.index.to_string();
        if errored.at > 0 {
            self.state.at = errored.at;
        }
        self.begin(&id, self.state.at);
        self.state.step = Some(errored.index);
        self.state.last = Last::Failed(Box::new(errored.failure));
    }

    /// A person's prompt: it ends the turn before it, which no `Stop` closed, and begins one.
    fn prompt(&mut self, id: String, at: u64, step: &Value) {
        self.settle();
        self.begin(&id, at);
        let text = prompt(step["content"].as_str().unwrap_or_default());
        if !text.is_empty() {
            self.events.push(Event::Words {
                at,
                id,
                voice: Voice::Person,
                text: text.to_owned(),
                message: None,
                call: None,
                clips: Vec::new(),
            });
        }
        self.state.last = Last::Other;
    }

    /// The turn that `id` is in, begun where none is open: a sub-agent's run has no
    /// prompt of a person's, and its first step begins it.
    fn begin(&mut self, id: &str, at: u64) {
        if self.state.open.is_none() {
            self.state.open = Some(id.to_owned());
            self.events.push(Event::TurnBegan {
                at,
                turn: Some(id.to_owned()),
            });
        }
    }

    fn response(&mut self, id: String, at: u64, step: &Value) {
        self.begin(&id, at);
        let said = |key: &str| {
            step[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        };
        if let Some(thinking) = said("thinking") {
            self.events.push(Event::Words {
                at,
                id: format!("{id}.thinking"),
                voice: Voice::Thought,
                text: thinking.to_owned(),
                message: Some(id.clone()),
                call: None,
                clips: Vec::new(),
            });
        }
        if let Some(text) = said("content") {
            self.events.push(Event::Words {
                at,
                id: id.clone(),
                voice: Voice::Agent,
                text: text.to_owned(),
                message: Some(id.clone()),
                call: None,
                clips: Vec::new(),
            });
        }
        let count = |key: &str| step[key].as_u64().unwrap_or(0);
        if step.get("input_tokens").is_some() || step.get("cache_read_tokens").is_some() {
            // Antigravity writes uncached fresh input in `input_tokens` separately from
            // `cache_read_tokens`; Steery's `Tokens.input` is total input including cache reads.
            let cached = count("cache_read_tokens");
            self.events.push(Event::Tokens {
                at,
                count: Count::Response,
                response: Some(id.clone()),
                model: None,
                input: count("input_tokens").saturating_add(cached),
                cached,
                cache_write: None,
                output: count("output_tokens"),
                reasoning: 0,
                context_left: None,
            });
        }
        if step["status"] == "CANCELED" {
            self.state.last = Last::Other;
            return;
        }
        let calls = step["tool_calls"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let first = step["step_index"].as_u64().unwrap_or_default() + 1;
        for (place, recorded) in (first..).zip(calls) {
            let tool = recorded["name"].as_str().unwrap_or_default();
            let call = call(
                &place.to_string(),
                tool,
                recorded.get("args").cloned().unwrap_or(Value::Null),
            );
            // Defer `CallBegan` until the `GENERIC` result step so tool timings come from
            // step execution timestamps (step DB 5.32/5.6 -> 5.8, else `Created At:`/`Completed At:`)
            // rather than `PLANNER_RESPONSE.created_at`.
            self.state.calls.push(call);
        }
        self.state.last = if calls.is_empty() {
            Last::Answer
        } else {
            Last::Other
        };
    }

    /// A call's result: its own step, whose index is the call's id.
    fn result(&mut self, at: u64, step: &Value) {
        let index = step["step_index"].as_u64().unwrap_or_default();
        let id = index.to_string();
        let Some(place) = self.state.calls.iter().position(|call| call.id == id) else {
            return;
        };
        let call = self.state.calls.remove(place);
        let call_id = call.id.clone();
        let is_subagent = call.tool == INVOKE_SUBAGENT;
        let parsed = result(step);
        let timing = self.step_timing(index);
        // Background commands write `status: "RUNNING"` when handed off, then later
        // overwrite metadata 5.8 once the background task exits; ignore 5.8 for `RUNNING`
        // steps so replaying never shifts `CallEnded` into later turns.
        let running = step["status"] == "RUNNING";
        let began = timing
            .and_then(|timing| timing.started)
            .or(parsed.created_at)
            .unwrap_or(at);
        let ended = (!running)
            .then(|| timing.and_then(|timing| timing.completed))
            .flatten()
            .or(parsed.completed_at)
            .unwrap_or(at)
            .max(began);
        self.state.at = self.state.at.max(ended);
        let ok = !matches!(step["status"].as_str(), Some("ERROR" | "CANCELED"));
        let error = (!ok)
            .then(|| wire::first_line(&parsed.text, wire::TURN_ERROR))
            .flatten();
        self.events.push(Event::CallBegan { at: began, call });
        self.events.push(Event::CallEnded {
            at: ended,
            id: call_id.clone(),
            ok,
            chars: parsed.text.chars().count() as u64,
            tail: tail(&parsed.text),
            waited: Vec::new(),
            error,
        });
        if !parsed.text.is_empty() {
            self.events.push(Event::Words {
                at: ended,
                id: format!("{call_id}.result"),
                voice: Voice::Tool,
                text: parsed.text.clone(),
                message: None,
                call: Some(call_id.clone()),
                clips: Vec::new(),
            });
        }
        if is_subagent && let Some(child) = spawned(&parsed.text) {
            self.events.push(Event::SubAgent {
                at: ended,
                external_id: child.to_owned(),
                call: Some(call_id),
                state: None,
                error: None,
            });
        }
        self.state.last = Last::Other;
    }

    /// The open turn ends with the newest step: finished on an answer, failed on the
    /// service's error, interrupted on anything else (a call that never returned, a
    /// process stopped mid-step).
    fn settle(&mut self) {
        let Some(turn) = self.state.open.take() else {
            return;
        };
        let (state, failure) = match std::mem::take(&mut self.state.last) {
            Last::Answer => (TurnState::Finished, None),
            Last::Error(line) => (TurnState::Failed, Some(failure(line))),
            Last::Failed(failure) => (TurnState::Failed, Some(*failure)),
            Last::Other => (TurnState::Interrupted, None),
        };
        self.state.calls.clear();
        self.events.push(Event::TurnEnded {
            at: self.state.at,
            turn: Some(turn),
            state,
            failure,
        });
    }
}

/// The prompt a person wrote: the text inside `<USER_REQUEST>`, else the whole content.
fn prompt(content: &str) -> &str {
    content
        .split_once("<USER_REQUEST>")
        .and_then(|(_, rest)| rest.split_once("</USER_REQUEST>"))
        .map_or(content, |(request, _)| request)
        .trim()
}

/// The first line of a person's prompt, as a title.
pub(super) fn title(content: &str) -> Option<String> {
    prompt(content)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Parsed timing headers and body text from a `GENERIC` call result step.
struct StepResult {
    created_at: Option<u64>,
    completed_at: Option<u64>,
    text: String,
}

/// Parse and strip the leading `Created At:` and `Completed At:` headers that Antigravity
/// writes at the top of a `GENERIC` call result's `content`.
fn result(step: &Value) -> StepResult {
    let content = step["content"].as_str().unwrap_or_default();
    let mut created_at = None;
    let mut completed_at = None;
    let mut lines = content.lines().peekable();
    while let Some(&line) = lines.peek() {
        if let Some(ts) = line.strip_prefix("Created At: ") {
            created_at = created_at.or_else(|| millis(ts.trim()));
            lines.next();
        } else if let Some(ts) = line.strip_prefix("Completed At: ") {
            completed_at = completed_at.or_else(|| millis(ts.trim()));
            lines.next();
        } else {
            break;
        }
    }
    let body: Vec<&str> = lines.collect();
    let body = body.join("\n");
    let text = if body.trim().is_empty() {
        step["error"].as_str().unwrap_or_default().to_owned()
    } else {
        body
    };
    StepResult {
        created_at,
        completed_at,
        text,
    }
}

/// The id of the conversation an `invoke_subagent` result says it created:
/// `"conversationId": "<id>"`.
fn spawned(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once("\"conversationId\"")?;
    let rest = rest
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    let (id, _) = rest.split_once('"')?;
    (!id.is_empty()).then_some(id)
}

/// The service's error, as Antigravity wrote it: `API error (attempt N): Error 429,
/// Message: ..., Status: RESOURCE_EXHAUSTED, ...`.
pub(super) fn failure(line: String) -> Failure {
    let http_status = line
        .split_once("Error ")
        .and_then(|(_, rest)| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok());
    let code = line
        .split_once("Status: ")
        .and_then(|(_, rest)| rest.split([',', ' ']).next())
        .filter(|code| !code.is_empty())
        .map(str::to_owned);
    Failure {
        kind: kind(http_status, code.as_deref()),
        service: http_status.is_some(),
        http_status,
        code,
        retry_at: None,
        provider: None,
        model: None,
        thinking: None,
        line,
    }
}

/// The kind of a service's error, by its HTTP status and its gRPC status.
pub(super) fn kind(http_status: Option<u16>, code: Option<&str>) -> FailureKind {
    match (http_status, code) {
        (Some(429), _) | (_, Some("RESOURCE_EXHAUSTED")) => FailureKind::RateLimit,
        (Some(401 | 403), _) | (_, Some("UNAUTHENTICATED" | "PERMISSION_DENIED")) => {
            FailureKind::SignIn
        }
        _ => FailureKind::Other,
    }
}

/// Unwrap a string field from `call_mcp_tool` arguments: `PreToolUse` hook documents pass plain
/// JSON strings (`"steery"`), while `transcript.jsonl` encodes each argument value as a JSON
/// string literal (`"\"steery\""`).
fn mcp_field_str(value: &Value) -> Option<String> {
    let raw = value.as_str()?;
    if raw.starts_with('"')
        && let Ok(unquoted) = serde_json::from_str::<String>(raw)
    {
        return Some(unquoted);
    }
    Some(raw.to_owned())
}

/// Unwrap the inner `Arguments` map carried by `call_mcp_tool` so Steery's `PreToolUse` witness
/// hashes and policy checks see the exact MCP tool arguments instead of the outer
/// `{Arguments, ServerName, ToolName}` wrapper.
fn mcp_arguments(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(Value::String(raw)) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| serde_json::json!({})),
        _ => serde_json::json!({}),
    }
}

/// The call named `name`, with its group. Antigravity names a loaded MCP tool
/// `mcp_<server>_<tool>`, and calls one it did not load through `call_mcp_tool` with its
/// `ServerName`, `ToolName` and inner `Arguments`.
pub(super) fn call(id: &str, name: &str, input: Value) -> Call {
    use steery_driver_common::calls as shared;

    let (served, input) = if name == CALL_MCP_TOOL {
        let found = mcp_field_str(&input["ServerName"]).zip(mcp_field_str(&input["ToolName"]));
        let unwrapped = if found.is_some() {
            mcp_arguments(input.get("Arguments"))
        } else {
            input
        };
        (found, unwrapped)
    } else if let Some(rest) = name.strip_prefix("mcp__") {
        let (server, tool) = match rest.split_once("__") {
            Some((server, tool)) => (server.to_owned(), tool.to_owned()),
            None => {
                let lowered = rest.to_lowercase();
                let (server_l, _) = shared::split_single_underscore_mcp(&lowered, &[]);
                let named = shared::original_server(rest, 0, server_l);
                let tail = rest
                    .get(named.len()..)
                    .and_then(|s| s.strip_prefix('_'))
                    .unwrap_or("");
                (named.to_owned(), tail.to_owned())
            }
        };
        (Some((server, tool)), input)
    } else if let Some(rest) = name.strip_prefix("mcp_") {
        let lowered = rest.to_lowercase();
        let (server_l, _) = shared::split_single_underscore_mcp(&lowered, &[]);
        let named = shared::original_server(rest, 0, server_l);
        let tail = rest
            .get(named.len()..)
            .and_then(|s| s.strip_prefix('_'))
            .unwrap_or("");
        let found = (!named.is_empty() && !tail.is_empty())
            .then(|| (named.to_owned(), tail.to_owned()));
        (found, input)
    } else {
        (None, input)
    };
    let (tool, group, server, steery) = match served {
        Some((server, tool)) => {
            let server_l = server.to_lowercase();
            let tool_l = tool.to_lowercase();
            let (group, named_server) = shared::served(&server_l, &tool_l, &server, &[]);
            let steery = shared::steery_tool(&server, &tool);
            (format!("mcp__{server}__{tool}"), group, named_server, steery)
        }
        None => (name.to_owned(), group(name), None, None),
    };
    let edited_paths = shared::edited_paths(group, &input);
    Call {
        id: id.to_owned(),
        tool,
        input,
        group,
        server,
        steery,
        asks: None,
        parent: None,
        response: None,
        edited_paths,
    }
}

/// The group of one of Antigravity's own tools via [`steery_driver_common::calls::plain`],
/// stripping any `namespace:` prefix and keeping Antigravity's `*_browser_*` pixel tools.
fn group(name: &str) -> Group {
    let bare = name.rsplit_once(':').map_or(name, |(_, rest)| rest);
    let lowered = bare.to_lowercase();
    if lowered.contains("_browser_") || lowered.ends_with("_browser_pixel") {
        return Group::Browser;
    }
    steery_driver_common::calls::plain(&lowered)
}

/// The last 8 lines of a result.
fn tail(text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let kept = lines[lines.len().saturating_sub(8)..].join("\n");
    (!kept.trim().is_empty()).then_some(kept)
}

/// Milliseconds since 1970 of an RFC 3339 time.
pub use steery_driver_common::time::millis;

/// Cap pending `Call.input` payloads before serializing `Cursor.st.calls` so incremental
/// cursors stay bounded across batches even when `write_file` or `edit_file` calls carry
/// multi-kilobyte arguments.
fn bound_cursor_calls(calls: &mut [Call]) {
    let mut remaining = CURSOR_CALLS_INPUT_TOTAL;
    for call in calls {
        if remaining == 0 {
            call.input = Value::Null;
            continue;
        }
        let limit = remaining.min(CURSOR_CALL_INPUT_MAX);
        let raw_len = serde_json::to_vec(&call.input).map_or(usize::MAX, |v| v.len());
        if raw_len <= limit {
            remaining = remaining.saturating_sub(raw_len);
            continue;
        }
        let trimmed = trim_json_value(&call.input, CURSOR_CALL_DEPTH_MAX);
        let trimmed_len = serde_json::to_vec(&trimmed).map_or(usize::MAX, |v| v.len());
        if trimmed_len <= limit {
            call.input = trimmed;
            remaining = remaining.saturating_sub(trimmed_len);
            continue;
        }
        let compact = compact_object_fields(&trimmed, limit);
        let compact_len = serde_json::to_vec(&compact).map_or(usize::MAX, |v| v.len());
        if compact_len <= limit {
            call.input = compact;
            remaining = remaining.saturating_sub(compact_len);
        } else {
            call.input = Value::Null;
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let ellipsis = '…';
    let budget = max_bytes.saturating_sub(ellipsis.len_utf8());
    let mut end = budget.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + ellipsis.len_utf8());
    out.push_str(&s[..end]);
    out.push(ellipsis);
    out
}

fn trim_json_value(value: &Value, depth: usize) -> Value {
    match value {
        Value::String(s) => Value::String(truncate_utf8(s, CURSOR_CALL_STR_MAX)),
        Value::Array(items) => {
            if depth == 0 {
                return Value::Array(Vec::new());
            }
            Value::Array(
                items
                    .iter()
                    .take(CURSOR_CALL_COLLECTION_MAX)
                    .map(|item| trim_json_value(item, depth - 1))
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth == 0 {
                return Value::Object(serde_json::Map::new());
            }
            let mut out = serde_json::Map::new();
            for (k, v) in map.iter().take(CURSOR_CALL_COLLECTION_MAX) {
                out.insert(k.clone(), trim_json_value(v, depth - 1));
            }
            Value::Object(out)
        }
        scalar => scalar.clone(),
    }
}

fn compact_object_fields(value: &Value, limit: usize) -> Value {
    let Some(map) = value.as_object() else {
        return Value::Null;
    };
    let mut entries: Vec<(&String, &Value, usize)> = map
        .iter()
        .filter(|(_, v)| {
            matches!(
                v,
                Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
            )
        })
        .map(|(k, v)| {
            let size = k.len() + serde_json::to_vec(v).map_or(usize::MAX, |b| b.len());
            (k, v, size)
        })
        .collect();
    entries.sort_by_key(|(_, _, size)| *size);
    let mut out = serde_json::Map::new();
    for (k, v, _) in entries {
        out.insert(k.clone(), v.clone());
        if serde_json::to_vec(&out).map_or(usize::MAX, |b| b.len()) > limit {
            out.remove(k);
            break;
        }
    }
    if out.is_empty() {
        Value::Null
    } else {
        Value::Object(out)
    }
}

/// Milliseconds since 1970 of a file's last change.
pub use steery_driver_common::time::file_modified_ms as changed;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn antigravity_edit_calls_populate_edited_paths_even_after_cursor_truncation() {
        let mut write = call(
            "c1",
            "write_to_file",
            json!({"TargetFile": "/repo/src/app.rs", "CodeContent": "x".repeat(4096)}),
        );
        assert_eq!(write.group, Group::FilesEdit);
        assert_eq!(write.edited_paths, vec!["/repo/src/app.rs"]);

        let replace = call(
            "c2",
            "replace_file_content",
            json!({"AbsolutePath": "/repo/src/other.rs"}),
        );
        assert_eq!(replace.edited_paths, vec!["/repo/src/other.rs"]);

        let edit = call("c3", "edit_file", json!({"Path": "relative/file.rs"}));
        assert_eq!(edit.edited_paths, vec!["relative/file.rs"]);

        let read = call("c4", "view_file", json!({"AbsolutePath": "/repo/src/app.rs"}));
        assert!(read.edited_paths.is_empty());

        bound_cursor_calls(std::slice::from_mut(&mut write));
        assert_eq!(write.edited_paths, vec!["/repo/src/app.rs"]);
    }
}
