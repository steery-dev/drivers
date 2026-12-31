//! What a pi-family transcript's records say happened, as the protocol's events.
//!
//! A turn begins at a `user` message and ends at the assistant message that stops of its
//! own accord (`stop`), on an `error` or `aborted`. omp and pi retry a failed model call
//! themselves and write the failed attempt first, so an error ends its turn only once the
//! conversation went no further: a person's next message, retries given up (an `aborted`
//! answer with nothing in it), the process leaving (`session_exit`), or the transcript
//! still for [`SETTLE`]. Until then the error and what follows it are read again later.
//!
//! pi also says the thinking level a conversation runs at, what its tool results and its
//! own summaries spent, and, through Steery's plugin, a prompt past the model's limit.
//!
//! A `compaction` record is a `compacted` event. Steery's plugin writes who made a
//! compaction that is not Steery's own just before it ([`COMPACTION`]), and a compaction can
//! take minutes: a cause with no compaction yet and what follows it are read again later,
//! and a message before the compaction drops it.

use std::collections::{HashMap, VecDeque};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use steery_sdk::wire::harness::{
    Clip, Compactor, Count, Event, Execution, Failure, FailureKind, TurnState, Voice,
};

use crate::{Harness, calls};

/// The custom entry Steery's plugin appends in pi once pi gave up compacting a prompt over
/// the model's limit.
const CONTEXT_FULL: &str = "steery-context-full";

/// The custom entry Steery's plugin appends just before a compaction not Steery's own, saying
/// who made it: `{by: "harness", reason?}` or `{by: "person"}`.
const COMPACTION: &str = "steery-compaction";

/// How long a transcript that ends on a failed model call stays still before the failure
/// is the turn's end: longer than omp waits between its own retries.
pub const SETTLE: std::time::Duration = std::time::Duration::from_secs(60);

/// How many background jobs of one conversation are remembered with their starting call,
/// in each of two generations: the oldest are let go past them.
const JOBS: usize = 512;
/// How many conversations' jobs are remembered at once: past it they are all let go, and a
/// wait on a job whose start was let go names no call.
const CONVERSATIONS: usize = 256;
/// How many services of one conversation are remembered, and how many `wait` calls' beginnings.
const SERVICES: usize = 64;
const WAITS: usize = 64;
/// The most calls one call says it waited on: what Steery's server keeps.
const WAITED_MOST: usize = 8;

/// What reading one transcript needs besides its records.
pub struct Reading {
    pub harness: Harness,
    /// The transcript.
    pub file: PathBuf,
    /// omp's blob store, where a picture's bytes are kept by their digest.
    pub blobs: PathBuf,
    /// The folder the conversation runs in, against which a relative path is read.
    pub cwd: Option<PathBuf>,
    /// The MCP servers omp's configuration names.
    pub servers: Vec<String>,
    /// The conversation this one was forked from, and when the fork began: the records
    /// stamped before are the parent's, copied.
    pub fork: Option<(String, u64)>,
    /// The calls that started this conversation's background jobs, kept from one read to
    /// the next: a wait comes in a later read than the job it waits on.
    pub jobs: Jobs,
}

/// What a conversation's background work was started by: the call that started each job,
/// by the job's id, and the services, which run until they exit or are killed.
#[derive(Clone, Default)]
pub struct Jobs(Arc<Mutex<Kept>>);

#[derive(Default)]
struct Kept {
    young: HashMap<String, String>,
    old: HashMap<String, String>,
    /// The services, oldest first, at most [`SERVICES`].
    services: Vec<Service>,
    /// When each of the last [`WAITS`] `wait` calls began.
    waits: VecDeque<(String, u64)>,
}

/// A service the conversation started: its name, the call that started it, when that
/// call's result came and, once it exited or was killed, when.
struct Service {
    name: String,
    call: String,
    since: u64,
    until: Option<u64>,
}

impl Jobs {
    fn lock(&self) -> std::sync::MutexGuard<'_, Kept> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn started(&self, job: &str, call: &str) {
        let mut kept = self.lock();
        if kept.young.len() >= JOBS && !kept.young.contains_key(job) {
            kept.old = mem::take(&mut kept.young);
        }
        kept.young.insert(job.to_owned(), call.to_owned());
    }

    fn starter(&self, job: &str) -> Option<String> {
        let kept = self.lock();
        kept.young.get(job).or_else(|| kept.old.get(job)).cloned()
    }

    /// A service started by `call`, its result written at `at`. Read again, a start is no
    /// second service; a name started again later is a new one.
    fn service_started(&self, name: &str, call: &str, at: u64) {
        let mut kept = self.lock();
        if kept
            .services
            .iter()
            .any(|s| s.name == name && s.call == call)
        {
            return;
        }
        if kept.services.len() >= SERVICES {
            let gone = kept.services.iter().position(|s| s.until.is_some());
            kept.services.remove(gone.unwrap_or(0));
        }
        kept.services.push(Service {
            name: name.to_owned(),
            call: call.to_owned(),
            since: at,
            until: None,
        });
    }

    /// The service `name` that was running at `at` ended then. Read again, an end is no
    /// end of the service a later start began.
    fn service_ended(&self, name: &str, at: u64) {
        let mut kept = self.lock();
        if let Some(service) = kept
            .services
            .iter_mut()
            .rev()
            .find(|s| s.name == name && s.since <= at && s.until.is_none())
        {
            service.until = Some(at);
        }
    }

    fn wait_began(&self, call: &str, at: u64) {
        let mut kept = self.lock();
        if kept.waits.iter().any(|(wait, _)| wait == call) {
            return;
        }
        if kept.waits.len() >= WAITS {
            kept.waits.pop_front();
        }
        kept.waits.push_back((call.to_owned(), at));
    }

    /// The calls that started the services running when the wait `call` began: started
    /// before, not ended before; none where its beginning was not read.
    fn running(&self, call: &str) -> Vec<String> {
        let kept = self.lock();
        let Some(&(_, began)) = kept.waits.iter().find(|(wait, _)| wait == call) else {
            return Vec::new();
        };
        kept.services
            .iter()
            .filter(|s| s.since <= began && s.until.is_none_or(|until| until > began))
            .map(|s| s.call.clone())
            .collect()
    }
}

/// The [`Jobs`] of each transcript read.
#[derive(Default)]
pub struct Conversations(Mutex<HashMap<PathBuf, Jobs>>);

impl Conversations {
    pub fn jobs(&self, file: &Path) -> Jobs {
        let mut kept = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() >= CONVERSATIONS && !kept.contains_key(file) {
            kept.clear();
        }
        kept.entry(file.to_owned()).or_default().clone()
    }
}

/// omp's note after the results whose lines it cut.
const CUT: &str = "[Some lines truncated to";

/// The words of a failed result as its tool said them, without what omp or pi wrote round
/// them: from where the harness kept them whole (omp's shell trace/artifact, pi's
/// `details.fullOutputPath`, omp's MCP raw content), else from the result's text without
/// harness wrappers and truncation banners. None where omp's words are cut and no whole copy
/// is kept.
fn said_error(harness: Harness, file: &Path, message: &Value, said: &str) -> Option<String> {
    let details = message.get("details");
    let words = match harness {
        Harness::Omp => {
            if text(message, "toolName") == Some("bash") {
                Some(match kept_output(file, details) {
                    Some(whole) => shell_words(&whole),
                    None => mended(&shell_words(said), shell_output(details).as_deref()),
                })
            } else {
                raw_words(details).or_else(|| omp_words(message, said))
            }
        }
        Harness::Pi => {
            if text(message, "toolName") == Some("bash") {
                Some(match pi_kept_output(details) {
                    Some(whole) => pi_shell_words(&whole),
                    None => pi_shell_words(said),
                })
            } else {
                Some(said.to_owned())
            }
        }
    };
    words
        .map(|words| words.trim().to_owned())
        .filter(|words| !words.is_empty())
}

/// What a pi bash call wrote, whole, where pi saved truncated output to a temp file
/// (`details.fullOutputPath`). Only reads an existing absolute path, capped at [`KEPT_OUTPUT`].
fn pi_kept_output(details: Option<&Value>) -> Option<String> {
    let path = details?
        .get("fullOutputPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    let path = Path::new(path);
    if !path.is_absolute() {
        return None;
    }
    ends(path, KEPT_OUTPUT)
}

/// A pi bash call's text without pi's trailing status line and `[Showing ...]` truncation
/// banner. A call that wrote nothing is left with its status.
fn pi_shell_words(said: &str) -> String {
    let mut lines: Vec<&str> = said.trim_end().lines().collect();
    let mut status = None;
    while let Some(&last) = lines.last() {
        if last.starts_with("Command exited with code ")
            || last == "Command aborted"
            || last.starts_with("Command timed out after ")
            || last == "Command terminated without an exit code"
        {
            status = status.or(Some(last));
        } else if !(last.trim().is_empty()
            || (last.starts_with("[Showing ") && last.ends_with(']')))
        {
            break;
        }
        lines.pop();
    }
    let body = lines.join("\n");
    match body.trim() {
        "" | "(no output)" => status.unwrap_or_default().to_owned(),
        _ => body,
    }
}

/// The most of a shell call's whole output that its error carries: a longer one keeps its
/// first and last halves of this, in whole lines. A Steery failure line sits anywhere in it,
/// and the error goes in a frame of at most 16 MiB with the rest of a read.
const KEPT_OUTPUT: u64 = 1 << 20;

/// How many folders up from a transcript the lead's folder can be: a sub-agent's, a
/// sub-agent's own sub-agent's (`<lead>/<group>/<name>.jsonl`), and one more.
const FOLDERS_UP: usize = 3;

/// What a shell call wrote, whole, where omp kept it in an artifact because it shortened
/// the result: cut lines, a middle left out of a long output, or a filter's shorter form
/// (`details.meta`). The artifact `<id>.bash.log` (`<id>.bash-original.log` before a filter)
/// sits in the folder named for the lead's transcript, which its sub-agents' transcripts sit
/// in, theirs a folder deeper. None where omp kept no artifact or it is gone; at most
/// [`KEPT_OUTPUT`].
fn kept_output(file: &Path, details: Option<&Value>) -> Option<String> {
    let meta = details?.get("meta")?;
    let id = [
        "/minimized/artifactId",
        "/truncation/artifactId",
        "/limits/columnTruncated/artifactId",
    ]
    .iter()
    .find_map(|at| meta.pointer(at).and_then(Value::as_str))?;
    if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        return None;
    }
    let lead = file.with_extension("");
    // The lead's own folder, then each folder up from a sub-agent's transcript.
    std::iter::once(lead.as_path())
        .chain(file.ancestors().skip(1).take(FOLDERS_UP))
        .filter(|folder| {
            std::fs::symlink_metadata(folder).is_ok_and(|meta| meta.file_type().is_dir())
        })
        .flat_map(|folder| {
            ["bash-original", "bash"].into_iter().filter_map(move |kind| {
                let name = format!("{id}.{kind}.log");
                steery_driver_common::confine::confined_existing_file(folder, &[&name])
            })
        })
        .find_map(|artifact| ends(&artifact, KEPT_OUTPUT))
}

/// A file's text, whole where it is at most `most` bytes, else its first and last halves of
/// `most` in whole lines with a line `…` between them.
fn ends(path: &Path, most: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = steery_driver_common::confine::open_regular_ro(path).ok()?;
    let size = file.metadata().ok()?.len();
    if size <= most {
        let mut bytes = Vec::with_capacity(size as usize);
        file.read_to_end(&mut bytes).ok()?;
        return Some(String::from_utf8_lossy(&bytes).into_owned());
    }
    let half = most / 2;
    let mut head = vec![0; half as usize];
    file.read_exact(&mut head).ok()?;
    let mut tail = vec![0; half as usize];
    file.seek(SeekFrom::Start(size - half)).ok()?;
    file.read_exact(&mut tail).ok()?;
    let head = String::from_utf8_lossy(&head);
    let tail = String::from_utf8_lossy(&tail);
    let head = head.rsplit_once('\n').map_or("", |(whole, _)| whole);
    let tail = tail.split_once('\n').map_or("", |(_, whole)| whole);
    Some(format!("{head}\n…\n{tail}"))
}

/// The end omp gives a line of a result it cut at 768 bytes.
const CUT_LINE: char = '…';

/// A shell call's result text with each line that omp cut made whole again from what its
/// trace kept of the run. The trace keeps only the newest of what the run wrote, so it
/// mends the text and never stands in for it: a line it no longer holds stays as it was
/// cut, and every line omp kept whole stays where it was.
fn mended(said: &str, trace: Option<&str>) -> String {
    let Some(trace) = trace else {
        return said.to_owned();
    };
    said.lines()
        .map(|line| {
            line.strip_suffix(CUT_LINE)
                .filter(|kept| !kept.is_empty())
                .and_then(|kept| {
                    trace
                        .lines()
                        .find(|whole| whole.len() > kept.len() && whole.starts_with(kept))
                })
                .unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What a shell call wrote, in the order that omp's trace saw it: the newest of it only,
/// where the run wrote more than the trace keeps.
fn shell_output(details: Option<&Value>) -> Option<String> {
    let mut output: Vec<(u64, &str)> = details?
        .pointer("/trace/history")?
        .as_array()?
        .iter()
        .filter(|entry| text(entry, "kind") == Some("Output"))
        .filter_map(|entry| Some((entry.get("seq")?.as_u64()?, text(entry, "text")?)))
        .collect();
    output.sort_by_key(|(seq, _)| *seq);
    let output: String = output.into_iter().map(|(_, text)| text).collect();
    (!output.trim().is_empty()).then_some(output)
}

/// What an MCP tool answered, as it answered it, where omp kept it with its own error: for
/// a call through an `xd://` device (`details.xdev.inner`) or one made directly.
fn raw_words(details: Option<&Value>) -> Option<String> {
    let details = details?;
    [details.pointer("/xdev/inner"), Some(details)]
        .into_iter()
        .flatten()
        .filter(|kept| kept.get("isError").and_then(Value::as_bool) == Some(true))
        .find_map(|kept| {
            let words = texts(kept.get("rawContent"));
            (!words.trim().is_empty()).then_some(words)
        })
}

/// The text of a failed omp result without omp's own wrapping.
fn omp_words(message: &Value, said: &str) -> Option<String> {
    let tool = text(message, "toolName").unwrap_or_default();
    if tool == "bash" {
        return Some(shell_words(said));
    }
    let device = message.pointer("/details/xdev").is_some();
    let said = if device || tool.starts_with("mcp__") {
        said.strip_prefix("Error: ").unwrap_or(said)
    } else {
        said
    };
    // Where omp refused the arguments, it echoed them back and then the tool's docs.
    let refused = said.starts_with("Invalid args for xd://")
        || said.starts_with("Validation failed for tool ");
    let said = match said.split_once("\n\nReceived arguments:") {
        Some((before, _)) if refused => before,
        _ => said,
    };
    // A cut in what is kept leaves it no longer whole; a cut only in the echo, gone above,
    // does not.
    (!said.contains(CUT)).then(|| said.to_owned())
}

/// A shell call's text without omp's notes after it: its time and its status, and the
/// placeholder for no output. A call that wrote nothing is left with its status.
fn shell_words(said: &str) -> String {
    let mut lines: Vec<&str> = said.trim_end().lines().collect();
    let mut status = None;
    // omp's notes come after the output, in whichever order it wrote them: its status, its
    // time, and its mark of cut lines.
    while let Some(&last) = lines.last() {
        if last.starts_with("Command exited with code ") {
            status = status.or(Some(last));
        } else if !(last.trim().is_empty()
            || last.starts_with("Wall time: ")
            || last.starts_with(CUT))
        {
            break;
        }
        lines.pop();
    }
    let body = lines.join("\n");
    match body.trim() {
        "" | "(no output)" => status.unwrap_or_default().to_owned(),
        _ => body,
    }
}

/// One whole record on the conversation's path, and where it starts: `None` where it is
/// no JSON.
pub use steery_driver_common::tree::Record;

/// What a run of records came to.
pub struct Read {
    pub events: Vec<Event>,
    /// How many of the records these events are of: a failure still undecided and what
    /// follows it are left for the next read.
    pub consumed: usize,
    /// The fork event was said.
    pub forked: bool,
}

/// What a read does with what its records leave undecided at their end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The transcript may still go on: a failure still undecided, and a compaction's cause
    /// with no compaction yet, are left with everything after them for the next read.
    Open,
    /// The transcript stood still for [`SETTLE`]: a failure still undecided is its turn's
    /// end; a cause still waits for its compaction, which can take longer.
    Still,
    /// What was read stands: a batch that held back everything it read would never move on.
    Forced,
}

/// The events of `records`, read on from where `forked` says the fork stands.
pub fn read(reading: &Reading, records: &[Record], forked: bool, end: End) -> Read {
    let mut state = State {
        reading,
        at: 0,
        index: 0,
        forked,
        pending: None,
        cause: None,
        model: None,
        thinking: None,
        out: Vec::new(),
    };
    let mut consumed = records.len();
    for (index, record) in records.iter().enumerate() {
        state.index = index;
        if let Some(value) = &record.value {
            state.record(record.start, value);
        }
    }
    // A cause always comes after a failure still undecided: the failure's message drops any
    // cause before it.
    let cause = state.cause.take().filter(|_| end != End::Forced);
    let (held, ended) = match state.pending.take() {
        Some(pending) if end == End::Open => (Some(pending.held), None),
        Some(pending) => (cause.map(|cause| cause.held), Some(pending.ended())),
        None => (cause.map(|cause| cause.held), None),
    };
    if let Some(held) = held {
        state.out.truncate(held.mark);
        consumed = held.index;
        state.forked = held.forked;
    }
    state.out.extend(ended);
    Read {
        events: state.out,
        consumed,
        forked: state.forked,
    }
}

/// A record left for the next read with everything after it: which it is, how many events
/// came before it, and where the fork stood.
struct Held {
    index: usize,
    mark: usize,
    forked: bool,
}

/// A failed model call whose turn may still go on.
struct Pending {
    at: u64,
    failure: Failure,
    held: Held,
}

impl Pending {
    fn ended(self) -> Event {
        Event::TurnEnded {
            at: self.at,
            turn: None,
            state: TurnState::Failed,
            failure: Some(self.failure),
        }
    }
}

/// Who made the compaction to come, as Steery's plugin wrote it ([`COMPACTION`]).
struct Cause {
    by: Compactor,
    held: Held,
}

impl State<'_> {
    /// What the conversation runs on now: a `model` event where the model, or in pi the
    /// thinking level, changed. omp's transcript says no level Steery reads: its level is
    /// the door's alone.
    fn runs_on(&mut self, at: u64, model: Option<String>, thinking: Option<&str>) {
        let thinking = thinking
            .filter(|_| self.reading.harness == Harness::Pi)
            .map(str::trim)
            .filter(|level| !level.is_empty())
            .map(str::to_owned);
        let model = model.or_else(|| self.model.clone());
        let thinking = thinking.or_else(|| self.thinking.clone());
        if model == self.model && thinking == self.thinking {
            return;
        }
        self.model = model;
        self.thinking = thinking;
        if let Some(model) = &self.model {
            self.out.push(Event::Model {
                at,
                model: model.clone(),
                provider: model
                    .split_once('/')
                    .map(|(provider, _)| provider.to_owned()),
                thinking: self.thinking.clone(),
            });
        }
    }
}

struct State<'a> {
    reading: &'a Reading,
    at: u64,
    /// Which record is being read.
    index: usize,
    forked: bool,
    pending: Option<Pending>,
    cause: Option<Cause>,
    /// What the conversation runs on, as last said.
    model: Option<String>,
    thinking: Option<String>,
    out: Vec<Event>,
}

impl State<'_> {
    fn record(&mut self, start: u64, record: &Value) {
        let kind = text(record, "type");
        let stamped = text(record, "timestamp").and_then(millis);
        if let Some(at) = stamped {
            self.at = at;
        }
        // The first record the fork wrote itself: everything before was its parent's.
        if !self.forked
            && let Some((parent, began)) = &self.reading.fork
            && !matches!(kind, Some("title" | "session"))
            && stamped.is_some_and(|at| at >= *began)
        {
            self.forked = true;
            self.out.push(Event::Fork {
                at: *began,
                parent: parent.clone(),
            });
        }
        let id = text(record, "id").map_or_else(|| format!("@{start}"), str::to_owned);
        let at = self.at;
        let pi = self.reading.harness == Harness::Pi;
        match kind {
            Some("model_change") => self.runs_on(at, selector(record), None),
            Some("thinking_level_change") => {
                self.runs_on(at, None, text(record, "thinkingLevel"));
            }
            Some("compaction") => {
                self.summarized(at, &id, record);
                let cause = self.cause.take();
                // History a fork copied was compacted for its parent.
                if self.reading.fork.is_none() || self.forked {
                    let by = match record.pointer("/details/steery").and_then(Value::as_str) {
                        Some(compaction) => Compactor::Steery {
                            compaction: compaction.to_owned(),
                        },
                        None => cause.map_or(Compactor::Harness { reason: None }, |cause| cause.by),
                    };
                    self.out.push(Event::Compacted {
                        at,
                        id,
                        by,
                        tokens_before: record.get("tokensBefore").and_then(Value::as_u64),
                        tokens_after: record.get("tokensAfter").and_then(Value::as_u64),
                    });
                }
            }
            Some("branch_summary") => self.summarized(at, &id, record),
            // pi counts what its own entries spent too.
            Some("usage") if pi => {
                if let Some(usage) = record.get("usage") {
                    self.out.push(tokens(at, &id, record, usage));
                }
            }
            Some("custom_message") if text(record, "customType") == Some("async-result") => {
                self.results(at, record);
            }
            Some("custom_message") if text(record, "customType") == Some("launch-completion") => {
                self.launched(at, record);
            }
            Some("custom") if text(record, "customType") == Some("session_exit") => {
                self.settle();
            }
            Some("custom") if text(record, "customType") == Some(COMPACTION) => {
                self.cause = record.get("data").and_then(compactor).map(|by| Cause {
                    by,
                    held: Held {
                        index: self.index,
                        mark: self.out.len(),
                        forked: self.forked,
                    },
                });
            }
            // Steery's plugin says so in pi, which classifies no error, once pi gave up
            // compacting a prompt over the model's limit.
            Some("custom") if pi && text(record, "customType") == Some(CONTEXT_FULL) => {
                if let Some(pending) = &mut self.pending {
                    pending.failure.kind = FailureKind::ContextFull;
                }
            }
            Some("message") => {
                self.cause = None;
                if let Some(message) = record.get("message") {
                    self.message(at, id, message);
                }
            }
            _ => {}
        }
    }

    /// A compaction's or a branch's summary: its words, and in pi what it spent.
    fn summarized(&mut self, at: u64, id: &str, record: &Value) {
        if let Some(summary) = text(record, "summary").filter(|s| !s.trim().is_empty()) {
            self.words(
                at,
                id.to_owned(),
                Voice::Summary,
                summary.to_owned(),
                None,
                Vec::new(),
            );
        }
        if self.reading.harness == Harness::Pi
            && let Some(usage) = record.get("usage")
        {
            self.out.push(tokens(at, id, record, usage));
        }
    }

    fn message(&mut self, at: u64, id: String, message: &Value) {
        match text(message, "role") {
            Some("user") => {
                self.settle();
                self.out.push(Event::TurnBegan { at, turn: None });
                // What a lead agent asks its sub-agent is no person's.
                if text(message, "attribution") != Some("agent") {
                    let (said, clips) = self.said(message.get("content"));
                    if !said.trim().is_empty() || !clips.is_empty() {
                        self.words(at, id, Voice::Person, said, None, clips);
                    }
                }
            }
            Some("fileMention") => {
                let clips = self.mentioned(message);
                if !clips.is_empty() {
                    self.words(at, id, Voice::Person, String::new(), None, clips);
                }
            }
            Some("assistant") => self.answer(at, id, message),
            Some("toolResult") => self.result(at, id, message),
            // developer, bashExecution, pythonExecution and the rest: nobody's words.
            _ => {}
        }
    }

    fn answer(&mut self, at: u64, id: String, message: &Value) {
        let stop = text(message, "stopReason");
        let blocks: &[Value] = message
            .get("content")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let typed = |kind: &str, field: &str| -> String {
            blocks
                .iter()
                .filter(|block| text(block, "type") == Some(kind))
                .filter_map(|block| text(block, field))
                .filter(|said| !said.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let thought = typed("thinking", "thinking");
        let said = typed("text", "text");
        let calls: Vec<&Value> = blocks
            .iter()
            .filter(|block| text(block, "type") == Some("toolCall"))
            .collect();
        // The model answered again: a failure before it was one omp got past.
        if stop != Some("error") && (!calls.is_empty() || !thought.is_empty() || !said.is_empty()) {
            self.pending = None;
        }
        let mark = self.out.len();
        let forked = self.forked;
        // The message's own `timestamp` is its key from its first live piece on (the
        // plugin's `live` frames): the entry id comes only once it is recorded.
        let key = message
            .get("timestamp")
            .and_then(Value::as_u64)
            .map(|stamp| stamp.to_string());
        if !thought.is_empty() {
            self.said_of(
                at,
                format!("{id}:thought"),
                key.clone(),
                Voice::Thought,
                thought,
            );
        }
        if !said.is_empty() {
            self.said_of(at, id.clone(), key, Voice::Agent, said);
        }
        for block in calls {
            let (Some(call), Some(name)) = (text(block, "id"), text(block, "name")) else {
                continue;
            };
            let input = block.get("arguments").cloned().unwrap_or(Value::Null);
            self.watched(at, call, name, &input);
            self.out.push(Event::CallBegan {
                at,
                call: calls::call(call, name, input, Some(&id), &self.reading.servers),
            });
        }
        self.runs_on(at, selector(message), text(message, "thinkingLevel"));
        if let Some(usage) = message.get("usage") {
            self.out.push(tokens(at, &id, message, usage));
        }
        match stop {
            Some("toolUse") | None => {}
            Some("error") => {
                self.pending = Some(Pending {
                    at,
                    failure: failure(message, at),
                    held: Held {
                        index: self.index,
                        mark,
                        forked,
                    },
                });
            }
            // Retries given up end the failed turn as failed; an abort alone interrupts it.
            Some("aborted") => match self.pending.take() {
                Some(pending) => self.out.push(pending.ended()),
                None => self.out.push(Event::TurnEnded {
                    at,
                    turn: None,
                    state: TurnState::Interrupted,
                    failure: None,
                }),
            },
            Some(_) => self.out.push(Event::TurnEnded {
                at,
                turn: None,
                state: TurnState::Finished,
                failure: None,
            }),
        }
    }

    /// A call's result: when it came, as omp stamped it on the message, and its text.
    fn result(&mut self, at: u64, id: String, message: &Value) {
        let Some(call) = text(message, "toolCallId") else {
            return;
        };
        let at = message
            .get("timestamp")
            .and_then(Value::as_u64)
            .unwrap_or(at);
        let said = texts(message.get("content"));
        if self.reading.harness == Harness::Pi
            && let Some(usage) = message.get("usage")
        {
            self.out.push(tokens(at, &id, message, usage));
        }
        let lines: Vec<&str> = said.lines().collect();
        let tail = lines[lines.len().saturating_sub(8)..].join("\n");
        let waited = self.waited(call, text(message, "toolName"), message.get("details"));
        let ok = message.get("isError").and_then(Value::as_bool) != Some(true);
        self.out.push(Event::CallEnded {
            at,
            id: call.to_owned(),
            ok,
            chars: said.chars().count() as u64,
            tail: (!tail.trim().is_empty()).then_some(tail),
            waited,
            error: if ok {
                None
            } else {
                said_error(self.reading.harness, &self.reading.file, message, &said)
            },
        });
        self.started(at, call, text(message, "toolName"), message.get("details"));
        if !said.trim().is_empty() {
            self.words(at, id, Voice::Tool, said, Some(call.to_owned()), Vec::new());
        }
        // `task` names the sub-agents it started by their jobs, which are their files.
        if text(message, "toolName") == Some("task") {
            let jobs = message
                .pointer("/details/progress")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|job| text(job, "id"));
            for job in jobs {
                if let Some(external_id) = self.sub_agent(job) {
                    self.out.push(Event::SubAgent {
                        at,
                        external_id,
                        call: Some(call.to_owned()),
                        state: Some(Execution::Running),
                        error: None,
                    });
                }
            }
        }
    }

    /// The calls that started what a result waited on: the background jobs it lists
    /// (`details.jobs`, as omp's `wait` answers; `id`, or `jobId` where a job is delivered
    /// on its own), then, for a `wait`, the services running when it began, which omp's
    /// `wait` blocks on without listing. Each call once, at most [`WAITED_MOST`]. What
    /// was not read is no call to name.
    fn waited(&self, call: &str, tool: Option<&str>, details: Option<&Value>) -> Vec<String> {
        let mut calls: Vec<String> = Vec::new();
        let listed = details
            .and_then(|details| details.get("jobs"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let starters = listed
            .filter_map(|job| text(job, "id").or_else(|| text(job, "jobId")))
            .filter_map(|job| self.reading.jobs.starter(job));
        let services = (tool == Some("wait"))
            .then(|| self.reading.jobs.running(call))
            .into_iter()
            .flatten();
        for starter in starters.chain(services) {
            if calls.len() < WAITED_MOST && !calls.contains(&starter) {
                calls.push(starter);
            }
        }
        calls
    }

    /// A call that begins a wait, or ends a service by killing it (`write` to
    /// `proc://<name>/kill`).
    fn watched(&self, at: u64, call: &str, name: &str, input: &Value) {
        match name {
            "wait" => self.reading.jobs.wait_began(call, at),
            "write" => {
                let killed = text(input, "path")
                    .and_then(|path| path.strip_prefix("proc://"))
                    .and_then(|path| path.strip_suffix("/kill"));
                if let Some(service) = killed {
                    self.reading.jobs.service_ended(service, at);
                }
            }
            _ => {}
        }
    }

    /// omp's `launch-completion`: the services (`details.daemons[]`) that exited, each at
    /// its `exitedAt`.
    fn launched(&self, at: u64, record: &Value) {
        let daemons = record.pointer("/details/daemons").and_then(Value::as_array);
        for daemon in daemons.into_iter().flatten() {
            if let Some(name) = text(daemon, "name") {
                let exited = daemon.get("exitedAt").and_then(Value::as_u64);
                self.reading.jobs.service_ended(name, exited.unwrap_or(at));
            }
        }
    }

    /// The background jobs and the service a result says it started, by the call: omp's
    /// `details.async` (`{jobId}`, or `true` with every sub-agent of a `task` in
    /// `details.progress`), an `eval` that left a running job its cell printed, named by
    /// `id`, and a `bash` that is a service (`details.service`).
    fn started(&self, at: u64, call: &str, tool: Option<&str>, details: Option<&Value>) {
        let Some(details) = details else { return };
        let job = |id: &str| self.reading.jobs.started(id, call);
        if let Some(background) = details
            .get("async")
            .filter(|background| background.is_object() || background.as_bool() == Some(true))
        {
            if let Some(id) = text(background, "jobId") {
                job(id);
            }
            let agents = details.get("progress").and_then(Value::as_array);
            for id in agents
                .into_iter()
                .flatten()
                .filter_map(|agent| text(agent, "id"))
            {
                job(id);
            }
        }
        if tool == Some("eval") {
            let cells = details.get("cells").and_then(Value::as_array);
            let views = cells
                .into_iter()
                .flatten()
                .filter_map(|cell| cell.get("views").and_then(Value::as_array))
                .flatten();
            for value in views.filter_map(|view| view.pointer("/view/value")) {
                if let Some(id) = text(value, "id")
                    && value.get("running").and_then(Value::as_bool) == Some(true)
                {
                    job(id);
                }
            }
        }
        // A service has no job: it is named, and runs until it exits or is killed.
        if let Some(service) = details.get("service")
            && let Some(name) = text(service, "name")
            && text(service, "state") != Some("failed")
        {
            self.reading.jobs.service_started(name, call, at);
        }
    }

    /// omp's `async-result`: one `<task-result id=… status=…>` for each background
    /// sub-agent that settled, named by its job: `completed`, `failed`, or `cancelled`
    /// with an `<abort-reason>`.
    fn results(&mut self, at: u64, record: &Value) {
        let said = texts(record.get("content"));
        for result in said.split("<task-result ").skip(1) {
            let result = result.split("</task-result>").next().unwrap_or(result);
            let opening = result.split('>').next().unwrap_or_default();
            let (Some(job), Some(status)) =
                (attribute(opening, "id"), attribute(opening, "status"))
            else {
                continue;
            };
            let state = match status {
                "completed" | "success" => Execution::Finished,
                "failed" | "error" => Execution::Failed,
                "cancelled" | "canceled" | "aborted" => Execution::Interrupted,
                _ => continue,
            };
            let error = ["error", "abort-reason"]
                .into_iter()
                .find_map(|tag| tagged(result, tag))
                .filter(|_| state != Execution::Finished)
                .map(one_line);
            if let Some(external_id) = self.sub_agent(job) {
                self.out.push(Event::SubAgent {
                    at,
                    external_id,
                    call: None,
                    state: Some(state),
                    error,
                });
            }
        }
    }

    /// The id of the sub-agent whose job is `job`: its transcript `<job>.jsonl` sits in the
    /// folder named for this one's, and its `session` header names it.
    fn sub_agent(&self, job: &str) -> Option<String> {
        if job.is_empty() || job.contains(['/', '\\']) || job.starts_with('.') {
            return None;
        }
        let file = self
            .reading
            .file
            .with_extension("")
            .join(format!("{job}.jsonl"));
        file.is_file()
            .then(|| crate::transcripts::head(&file).id)
            .map(|id| id.unwrap_or_else(|| job.to_owned()))
    }

    /// A failure still undecided is its turn's end.
    fn settle(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.out.push(pending.ended());
        }
    }

    fn words(
        &mut self,
        at: u64,
        id: String,
        voice: Voice,
        text: String,
        call: Option<String>,
        clips: Vec<Clip>,
    ) {
        self.out.push(Event::Words {
            at,
            id,
            voice,
            text,
            message: None,
            call,
            clips,
        });
    }

    /// An assistant message's words of one voice, named for the message they are of.
    fn said_of(
        &mut self,
        at: u64,
        id: String,
        message: Option<String>,
        voice: Voice,
        text: String,
    ) {
        self.out.push(Event::Words {
            at,
            id,
            voice,
            text,
            message,
            call: None,
            clips: Vec::new(),
        });
    }

    /// A person's message: its text, and the pictures it carried.
    fn said(&self, content: Option<&Value>) -> (String, Vec<Clip>) {
        match content {
            Some(Value::String(said)) => (said.clone(), Vec::new()),
            Some(Value::Array(blocks)) => {
                let clips = blocks
                    .iter()
                    .filter(|block| text(block, "type") == Some("image"))
                    .filter_map(|block| self.picture(block, None))
                    .collect();
                (texts(content), clips)
            }
            _ => (String::new(), Vec::new()),
        }
    }

    /// omp's `fileMention`: the files a person named, each a picture where omp read one.
    fn mentioned(&self, message: &Value) -> Vec<Clip> {
        message
            .get("files")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|file| {
                let named = PathBuf::from(text(file, "path")?);
                let path = if named.is_absolute() {
                    named
                } else {
                    self.reading.cwd.as_ref()?.join(named)
                };
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned);
                match file.get("image") {
                    Some(image) => self.picture(image, name),
                    None => Some(Clip::Path { path, name }),
                }
            })
            .collect()
    }

    /// `{data, mimeType}`: the bytes in the record, or `blob:sha256:<digest>`, the file omp
    /// keeps them in.
    fn picture(&self, image: &Value, name: Option<String>) -> Option<Clip> {
        let data = text(image, "data")?;
        let media_type = text(image, "mimeType").map(str::to_owned);
        match data.strip_prefix("blob:sha256:") {
            Some(digest) => {
                let kept = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
                let path = self.reading.blobs.join(digest);
                (kept && path.is_file()).then_some(Clip::File {
                    path,
                    media_type,
                    name,
                })
            }
            None => (!data.is_empty()).then(|| Clip::Bytes {
                data: data.to_owned(),
                media_type,
                name,
            }),
        }
    }
}

/// Who Steery's plugin says made the compaction after its entry ([`COMPACTION`]).
fn compactor(data: &Value) -> Option<Compactor> {
    match text(data, "by")? {
        "person" => Some(Compactor::Person),
        "harness" => Some(Compactor::Harness {
            reason: text(data, "reason").map(str::to_owned),
        }),
        _ => None,
    }
}

/// What one entry off the conversation's path spent, as its own `tokens`: an assistant's
/// answer, and in pi also a tool's result and pi's own summaries and `usage` entries. Each
/// is named by its entry's id, as on the path, so a response said twice counts once.
pub fn spent(reading: &Reading, record: &Value) -> Option<Event> {
    let id = text(record, "id")?;
    let at = text(record, "timestamp").and_then(millis).unwrap_or(0);
    let pi = reading.harness == Harness::Pi;
    match text(record, "type")? {
        "message" => {
            let message = record.get("message")?;
            let usage = message.get("usage")?;
            match text(message, "role")? {
                "assistant" => Some(tokens(at, id, message, usage)),
                "toolResult" if pi => {
                    let at = message
                        .get("timestamp")
                        .and_then(Value::as_u64)
                        .unwrap_or(at);
                    Some(tokens(at, id, message, usage))
                }
                _ => None,
            }
        }
        "compaction" | "branch_summary" | "usage" if pi => {
            Some(tokens(at, id, record, record.get("usage")?))
        }
        _ => None,
    }
}

/// One response's `usage`: `input` counts what the model read, the cache's reads and
/// writes included; `cacheWrite1h` is part of `cacheWrite`, and `totalTokens` the sum.
fn tokens(at: u64, response: &str, message: &Value, usage: &Value) -> Event {
    let number = |name: &str| usage.get(name).and_then(Value::as_u64);
    let cached = number("cacheRead").unwrap_or(0);
    let cache_write = number("cacheWrite");
    Event::Tokens {
        at,
        count: Count::Response,
        response: Some(response.to_owned()),
        model: selector(message),
        input: number("input").unwrap_or(0) + cached + cache_write.unwrap_or(0),
        cached,
        cache_write,
        output: number("output").unwrap_or(0),
        reasoning: number("reasoning").unwrap_or(0),
        context_left: None,
    }
}

/// A record's model as the harness selects it: `provider/model`, from a message's
/// `model` or a `model_change`'s `modelId` (pi) or `model` (omp, already a selector).
fn selector(message: &Value) -> Option<String> {
    let model = text(message, "modelId")
        .or_else(|| text(message, "model"))?
        .trim();
    if model.is_empty() {
        return None;
    }
    Some(
        match text(message, "provider").filter(|provider| !provider.is_empty()) {
            Some(provider) if !model.starts_with(&format!("{provider}/")) => {
                format!("{provider}/{model}")
            }
            _ => model.to_owned(),
        },
    )
}

/// Why a model call failed, as omp classified it: the HTTP status it kept, and its own
/// `errorId` (pi-ai `error/flags.ts`, the same in omp 18.4.12). Never read from wording.
fn failure(message: &Value, at: u64) -> Failure {
    const CLASSIFIED: u64 = 0x1000;
    const KINDS: u64 = 0xFFFF_E000;
    const AUTH_FAILED: u64 = 0x0100_0000;
    const USAGE_LIMIT: u64 = 0x8_0000;
    const CONTEXT_OVERFLOW: u64 = 0x80_0000;
    let http_status = message
        .get("errorStatus")
        .and_then(Value::as_u64)
        .filter(|status| (100..=599).contains(status))
        .and_then(|status| u16::try_from(status).ok());
    let id = message.get("errorId").and_then(Value::as_u64).unwrap_or(0);
    let classified = |bit: u64| id & (CLASSIFIED | bit) == CLASSIFIED | bit;
    // omp's own word for a sign-in it could not make: a classified id of that kind alone.
    let code =
        (id & CLASSIFIED != 0 && id & KINDS == AUTH_FAILED).then(|| "auth-failed".to_owned());
    let limited = http_status.is_some_and(|status| matches!(status, 429 | 503 | 529))
        || classified(USAGE_LIMIT);
    let kind = if classified(CONTEXT_OVERFLOW) {
        FailureKind::ContextFull
    } else if match http_status {
        Some(status) => status == 401,
        None => code.is_some(),
    } {
        FailureKind::SignIn
    } else if limited {
        FailureKind::RateLimit
    } else {
        FailureKind::Other
    };
    let said = text(message, "errorMessage").unwrap_or_default();
    Failure {
        kind,
        line: one_line(said),
        service: http_status.is_some() || limited,
        http_status,
        code,
        retry_at: retry_at(said, message, at),
        provider: text(message, "provider")
            .filter(|provider| !provider.is_empty())
            .map(str::to_owned),
        model: selector(message),
        thinking: None,
    }
}

/// When the provider takes requests again: omp ends the error it keeps with its own
/// `retry-after-ms=<ms>` once the provider said how long to wait, counted from when the
/// answer came (`completedAt`).
fn retry_at(said: &str, message: &Value, at: u64) -> Option<u64> {
    const MARK: &str = "retry-after-ms=";
    let wait = &said[said.find(MARK)? + MARK.len()..];
    let wait: u64 = wait[..wait
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(wait.len())]
        .parse()
        .ok()?;
    message
        .get("completedAt")
        .and_then(Value::as_u64)
        .unwrap_or(at)
        .checked_add(wait)
}

/// The words of a content: itself where it is a string, else its text blocks joined.
fn texts(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(said)) => said.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| text(block, "type") == Some("text"))
            .filter_map(|block| text(block, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// What the first `<tag>…</tag>` in `said` holds, trimmed.
fn tagged<'a>(said: &'a str, tag: &str) -> Option<&'a str> {
    let rest = said.split_once(&format!("<{tag}>"))?.1;
    Some(rest.split_once(&format!("</{tag}>"))?.0.trim())
}

/// The value of `name="…"` in a tag's opening.
fn attribute<'a>(opening: &'a str, name: &str) -> Option<&'a str> {
    let rest = opening.split_once(&format!("{name}=\""))?.1;
    rest.split_once('"').map(|(value, _)| value)
}

/// Words as one line: every run of whitespace one space.
fn one_line(said: &str) -> String {
    said.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

/// An RFC 3339 time in milliseconds since 1970.
pub fn millis(at: &str) -> Option<u64> {
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    u64::try_from(at.timestamp_millis()).ok()
}

/// omp's blob store for a transcript: `blobs` beside the `sessions` folder it is filed
/// under, else beside omp's own.
pub fn blobs(file: &Path, root: &Path) -> PathBuf {
    file.ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "sessions"))
        .and_then(Path::parent)
        .unwrap_or(root)
        .join("blobs")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcripts::tests::{Home, read};
    use serde_json::json;

    const FILED: &str = ".omp/agent/sessions/--tmp--/2026-10-01T13-00-00-000Z_f1.jsonl";
    const SESSION: &str = r#"{"type":"session","version":3,"id":"f1","cwd":"/tmp","timestamp":"2026-10-01T13:00:00Z"}"#;
    const ASKED: &str = r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-01T13:19:00Z","message":{"role":"user","content":[{"type":"text","text":"go on"}]}}"#;

    /// The process leaving, after the entry `parent`.
    fn exit(parent: &str) -> String {
        json!({"type": "custom", "customType": "session_exit", "id": "z", "parentId": parent,
            "timestamp": "2026-10-01T13:20:00Z"})
        .to_string()
    }

    /// A model call that failed, with the fields given, as the entry `id` under `parent`.
    fn failed(id: &str, parent: &str, fields: Value) -> String {
        let mut message = json!({"role": "assistant", "stopReason": "error", "content": [],
            "provider": "anthropic", "model": "claude-opus-5"});
        message
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        json!({"type": "message", "id": id, "parentId": parent,
            "timestamp": "2026-10-01T13:19:26.216Z", "message": message})
        .to_string()
    }

    fn failures(events: &[Event]) -> Vec<(u64, &Failure)> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::TurnEnded {
                    at,
                    state: TurnState::Failed,
                    failure: Some(failure),
                    ..
                } => Some((*at, failure)),
                _ => None,
            })
            .collect()
    }

    /// The one failure a transcript says that ends on a failed call `y`, then `after` (one
    /// entry `x` at most), then the process leaving.
    fn failure(harness: Harness, fields: Value, after: Option<&str>) -> Failure {
        let home = Home::new("failure");
        let filed = match harness {
            Harness::Omp => FILED.to_owned(),
            Harness::Pi => FILED.replace(".omp", ".pi"),
        };
        let mut records = vec![
            SESSION.to_owned(),
            ASKED.to_owned(),
            failed("y", "a", fields),
        ];
        records.extend(after.map(str::to_owned));
        records.push(exit(if after.is_some() { "x" } else { "y" }));
        home.write(&filed, &records);
        let got = read(&home.store(harness, None), "f1", None, None);
        let [(_, failure)] = failures(&got.events)[..] else {
            panic!("one failed turn: {:#?}", got.events);
        };
        failure.clone()
    }

    /// A failed turn says why by the harness's own classification, never its wording: the
    /// HTTP status it kept and its `errorId`; with the provider and the model as the
    /// harness selects it, and when the provider takes requests again where it said.
    #[test]
    fn a_failed_turn_says_why_by_the_harness_own_classification() {
        assert_eq!(
            failure(
                Harness::Omp,
                json!({"errorStatus": 429, "errorMessage": "Too many requests"}),
                None
            ),
            Failure {
                kind: FailureKind::RateLimit,
                line: "Too many requests".into(),
                service: true,
                http_status: Some(429),
                code: None,
                retry_at: None,
                provider: Some("anthropic".into()),
                model: Some("anthropic/claude-opus-5".into()),
                thinking: None,
            }
        );
        let kind = |fields: Value| {
            let failure = failure(Harness::Omp, fields, None);
            (failure.kind, failure.http_status, failure.code)
        };
        assert_eq!(
            kind(json!({"errorId": 0x0100_1000, "errorMessage": "No API key for provider"})),
            (FailureKind::SignIn, None, Some("auth-failed".to_owned())),
            "a provider omp holds no key for"
        );
        assert_eq!(
            kind(json!({"errorStatus": 403, "errorId": 17_321_984})),
            (FailureKind::RateLimit, Some(403), None),
            "a spent quota carries the sign-in flag beside a usage limit"
        );
        assert_eq!(
            kind(json!({"errorId": 401})),
            (FailureKind::Other, None, None),
            "a bare number is no classification"
        );
        assert_eq!(
            kind(json!({"errorId": 0x80_1000})).0,
            FailureKind::ContextFull
        );
        let limited = failure(
            Harness::Omp,
            json!({"errorStatus": 429, "errorId": 135_168, "completedAt": 1_790_860_766_214_u64,
                "errorMessage": "429 Rate limit reached retry-after-ms=90000\nRate limit reached"}),
            None,
        );
        assert_eq!(limited.retry_at, Some(1_790_860_766_214 + 90_000));
        // pi classifies no error: Steery's plugin says once pi gave up compacting.
        let full = r#"{"type":"custom","customType":"steery-context-full","id":"x","parentId":"y","timestamp":"2026-10-01T13:19:30Z"}"#;
        assert_eq!(
            failure(
                Harness::Pi,
                json!({"errorMessage": "prompt is too long"}),
                Some(full)
            )
            .kind,
            FailureKind::ContextFull
        );
    }

    /// A turn is failed only by its final outcome. A failed call the harness retried past
    /// is no event, and while the transcript may still go on, the failure is left for the
    /// next read; retries given up, or the person's next words, end the turn as failed,
    /// when the call failed.
    #[test]
    fn a_failure_the_harness_got_past_is_no_event() {
        let home = Home::new("got-past");
        let failure = failed("y", "a", json!({"errorMessage": "stream error: timed out"}));
        let file = home.write(FILED, &[SESSION, ASKED, failure.as_str()]);
        let store = home.store(Harness::Omp, None);
        let first = read(&store, "f1", None, None);
        assert!(failures(&first.events).is_empty(), "it may still go on");
        home.append(
            &file,
            &[
                r#"{"type":"message","id":"b","parentId":"y","timestamp":"2026-10-01T13:19:36Z","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":"k1","name":"write","arguments":{}}]}}"#.to_owned(),
                r#"{"type":"message","id":"c","parentId":"b","timestamp":"2026-10-01T13:19:37Z","message":{"role":"toolResult","toolCallId":"k1","content":[{"type":"text","text":"429 credit limit exceeded"}]}}"#.to_owned(),
                exit("c"),
            ],
        );
        let on = read(&store, "f1", None, Some(&first.cursor));
        assert!(failures(&on.events).is_empty(), "{:#?}", on.events);
        assert!(
            on.events
                .iter()
                .any(|event| matches!(event, Event::CallEnded { id, .. } if id == "k1")),
            "what came after the failure is read once it was decided"
        );

        let failed_at = millis("2026-10-01T13:19:26.216Z").unwrap();
        let given_up = r#"{"type":"message","id":"b","parentId":"y","timestamp":"2026-10-01T13:19:50Z","message":{"role":"assistant","stopReason":"aborted","content":[],"errorMessage":"Aborted after 3 retry attempts"}}"#;
        home.write(FILED, &[SESSION, ASKED, failure.as_str(), given_up]);
        let ended = read(&store, "f1", None, None);
        assert_eq!(
            failures(&ended.events)
                .iter()
                .map(|(at, _)| *at)
                .collect::<Vec<_>>(),
            [failed_at]
        );

        let typed = r#"{"type":"message","id":"b","parentId":"y","timestamp":"2026-10-01T13:20:00Z","message":{"role":"user","content":[{"type":"text","text":"try again"}]}}"#;
        home.write(FILED, &[SESSION, ASKED, failure.as_str(), typed]);
        let carried = read(&store, "f1", None, None).events;
        let at = carried
            .iter()
            .position(|event| matches!(event, Event::TurnEnded { .. }))
            .expect("the failed turn ended");
        assert_eq!(failures(&carried[at..=at]).len(), 1);
        assert!(matches!(carried[at + 1], Event::TurnBegan { .. }));
    }

    /// A person's words with no answer yet are a turn begun and not ended. Calls made side
    /// by side each begin and end by their own id, each when its own result says it came
    /// back, though omp writes the batch's results together once the last returned.
    #[test]
    fn calls_side_by_side_end_each_when_it_came_back() {
        let home = Home::new("side-by-side");
        let file = home.write(FILED, &[SESSION, ASKED]);
        let store = home.store(Harness::Omp, None);
        let asked = read(&store, "f1", None, None);
        assert!(matches!(asked.events[0], Event::TurnBegan { .. }));
        assert!(
            !asked
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnEnded { .. }))
        );

        home.append(
            &file,
            &[
                r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-04T19:05:56.294Z","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":"k1","name":"bash","arguments":{"command":"sleep 20"}},{"type":"toolCall","id":"k2","name":"bash","arguments":{"command":"sleep 6"}},{"type":"toolCall","id":"k3","name":"read","arguments":{"path":"runtime.sh"}}]}}"#,
                r#"{"type":"message","id":"c","parentId":"b","timestamp":"2026-10-04T19:06:16.652Z","message":{"role":"toolResult","toolCallId":"k1","toolName":"bash","timestamp":1791140776586,"content":[]}}"#,
                r#"{"type":"message","id":"d","parentId":"c","timestamp":"2026-10-04T19:06:16.701Z","message":{"role":"toolResult","toolCallId":"k2","toolName":"bash","timestamp":1791140762311,"content":[]}}"#,
                r#"{"type":"message","id":"e","parentId":"d","timestamp":"2026-10-04T19:06:16.789Z","message":{"role":"toolResult","toolCallId":"k3","toolName":"read","timestamp":1791140756309,"content":[]}}"#,
            ],
        );
        let calls = read(&store, "f1", None, Some(&asked.cursor));
        let mut began = Vec::new();
        let mut ended = Vec::new();
        for event in &calls.events {
            match event {
                Event::CallBegan { call, .. } => began.push(call.id.as_str()),
                Event::CallEnded { at, id, .. } => ended.push((id.as_str(), *at)),
                Event::TurnEnded { .. } => panic!("the turn goes on: {event:?}"),
                _ => {}
            }
        }
        assert_eq!(began, ["k1", "k2", "k3"]);
        assert_eq!(
            ended,
            [
                ("k1", 1_791_140_776_586),
                ("k2", 1_791_140_762_311),
                ("k3", 1_791_140_756_309)
            ]
        );
    }

    fn compactions(events: &[Event]) -> Vec<(&str, &Compactor, Option<u64>, Option<u64>)> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Compacted {
                    id,
                    by,
                    tokens_before,
                    tokens_after,
                    ..
                } => Some((id.as_str(), by, *tokens_before, *tokens_after)),
                _ => None,
            })
            .collect()
    }

    /// Each compaction is said with who made it and its tokens: Steery's by its marker, the
    /// harness's or the person's by the cause Steery's plugin wrote just before it, and one
    /// with none as the harness's, why unrecorded. A cause whose compaction has not come is
    /// read again with it; a message between them drops it. A branch's summary is no
    /// compaction, and a fork never says its parent's.
    #[test]
    fn a_compaction_says_who_made_it() {
        let home = Home::new("compacted");
        let file = home.write(
            FILED,
            &[
                SESSION,
                ASKED,
                r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-01T13:19:30Z","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}]}}"#,
                r#"{"type":"custom","customType":"steery-compaction","data":{"by":"harness","reason":"threshold"},"id":"c","parentId":"b","timestamp":"2026-10-01T13:19:31Z"}"#,
            ],
        );
        let store = home.store(Harness::Omp, None);
        let first = read(&store, "f1", None, None);
        assert!(compactions(&first.events).is_empty());
        assert!(
            first
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnEnded { .. })),
            "what came before the cause is read"
        );
        home.append(
            &file,
            &[
                r#"{"type":"compaction","id":"d","parentId":"c","timestamp":"2026-10-01T13:19:32Z","summary":"Resume prior conversation.","shortSummary":"Archived 89,486 chars","firstKeptEntryId":"b","tokensBefore":402796,"tokensAfter":95071,"method":"snapcompact","details":{"readFiles":[],"modifiedFiles":[]},"fromExtension":false,"preserveData":{"snapcompact":{"frames":[]}}}"#,
                r#"{"type":"compaction","id":"e","parentId":"d","timestamp":"2026-10-01T13:20:00Z","summary":"Resume prior conversation.","firstKeptEntryId":"b","tokensBefore":262897,"tokensAfter":116479,"details":{"steery":"01a13e6b-14c7-7e53-a21c-ed3fd44970cd"},"fromExtension":true}"#,
                r#"{"type":"custom","customType":"steery-compaction","data":{"by":"person"},"id":"f","parentId":"e","timestamp":"2026-10-01T13:21:00Z"}"#,
                r#"{"type":"message","id":"g","parentId":"f","timestamp":"2026-10-01T13:21:01Z","message":{"role":"user","content":[{"type":"text","text":"go on"}]}}"#,
                r#"{"type":"compaction","id":"h","parentId":"g","timestamp":"2026-10-01T13:22:00Z","summary":"Goal: boot","shortSummary":"I wrapped","firstKeptEntryId":"g","tokensBefore":483002,"details":{"readFiles":[],"modifiedFiles":[]},"fromExtension":false}"#,
                r#"{"type":"branch_summary","id":"i","parentId":"h","timestamp":"2026-10-01T13:23:00Z","fromId":"g","summary":"The branch left"}"#,
                r#"{"type":"custom","customType":"steery-compaction","data":{"by":"person"},"id":"j","parentId":"i","timestamp":"2026-10-01T13:24:00Z"}"#,
                r#"{"type":"compaction","id":"k","parentId":"j","timestamp":"2026-10-01T13:24:05Z","summary":"Goal: boot","firstKeptEntryId":"g","tokensBefore":120000,"tokensAfter":30000,"method":"soft","details":{},"fromExtension":false}"#,
            ],
        );
        let on = read(&store, "f1", None, Some(&first.cursor));
        let threshold = Compactor::Harness {
            reason: Some("threshold".into()),
        };
        let steery = Compactor::Steery {
            compaction: "01a13e6b-14c7-7e53-a21c-ed3fd44970cd".into(),
        };
        let unrecorded = Compactor::Harness { reason: None };
        assert_eq!(
            compactions(&on.events),
            [
                ("d", &threshold, Some(402_796), Some(95_071)),
                ("e", &steery, Some(262_897), Some(116_479)),
                ("h", &unrecorded, Some(483_002), None),
                ("k", &Compactor::Person, Some(120_000), Some(30_000)),
            ]
        );
        assert!(on.events.iter().any(|event| matches!(event,
            Event::Words { id, voice: Voice::Summary, .. } if id == "d")));

        // A fork copies its parent's records, stamped before it began.
        home.write(
            ".omp/agent/sessions/--tmp--/2026-10-01T14-00-00-000Z_f2.jsonl",
            &[
                r#"{"type":"session","version":3,"id":"f2","parentSession":"f1","cwd":"/tmp","timestamp":"2026-10-01T14:00:00Z"}"#,
                ASKED,
                r#"{"type":"compaction","id":"d","parentId":"a","timestamp":"2026-10-01T13:19:32Z","summary":"Resume prior conversation.","firstKeptEntryId":"a","tokensBefore":402796,"tokensAfter":95071,"method":"snapcompact","details":{},"fromExtension":false}"#,
                r#"{"type":"message","id":"l","parentId":"d","timestamp":"2026-10-01T14:01:00Z","message":{"role":"user","content":[{"type":"text","text":"and now"}]}}"#,
                r#"{"type":"custom","customType":"steery-compaction","data":{"by":"harness","reason":"overflow"},"id":"m","parentId":"l","timestamp":"2026-10-01T14:02:00Z"}"#,
                r#"{"type":"compaction","id":"n","parentId":"m","timestamp":"2026-10-01T14:02:30Z","summary":"Goal: boot","firstKeptEntryId":"l","tokensBefore":210000,"tokensAfter":40000,"method":"snapcompact","details":{},"fromExtension":false}"#,
            ],
        );
        let forked = read(&store, "f2", None, None);
        let overflow = Compactor::Harness {
            reason: Some("overflow".into()),
        };
        assert_eq!(
            compactions(&forked.events),
            [("n", &overflow, Some(210_000), Some(40_000))]
        );
    }

    /// A `wait` names the calls that started the background jobs it lists, each once, in
    /// the order listed, though it comes in a later read than the jobs' start; a job whose
    /// start was never read names none. omp's `wait` also blocks on the services it does
    /// not list: those running when it began, though one exited while it waited, not one
    /// killed before.
    #[test]
    fn a_wait_names_the_calls_that_started_what_it_waited_on() {
        let record = |id: &str, parent: &str, second: u32, message: Value| {
            json!({"type": "message", "id": id, "parentId": parent,
                "timestamp": format!("2026-10-01T13:21:{second:02}Z"), "message": message})
            .to_string()
        };
        let calls = |calls: &[(&str, &str, Value)]| {
            let calls: Vec<Value> = calls
                .iter()
                .map(|(id, name, arguments)| {
                    json!({"type": "toolCall", "id": id, "name": name, "arguments": arguments})
                })
                .collect();
            json!({"role": "assistant", "stopReason": "toolUse", "content": calls})
        };
        let result = |call: &str, name: &str, details: Value| {
            json!({"role": "toolResult", "toolCallId": call, "toolName": name,
                "content": [{"type": "text", "text": "Backgrounded"}], "details": details})
        };
        let service = |name: &str| json!({"service": {"name": name, "state": "ready", "pid": 7}});
        let none = json!({});
        let home = Home::new("waited");
        let file = home.write(
            FILED,
            &[
                SESSION.to_owned(),
                ASKED.to_owned(),
                record(
                    "b",
                    "a",
                    1,
                    calls(&[
                        ("k1", "bash", none.clone()),
                        ("k2", "task", none.clone()),
                        ("k0", "bash", json!({"name": "ship"})),
                    ]),
                ),
                record(
                    "c",
                    "b",
                    2,
                    result(
                        "k1",
                        "bash",
                        json!({"async": {"state": "running", "jobId": "bg_1", "type": "bash"}}),
                    ),
                ),
                record(
                    "d",
                    "c",
                    2,
                    result(
                        "k2",
                        "task",
                        json!({"async": {"state": "running", "jobId": "Alpha", "type": "task"},
                            "progress": [{"id": "Alpha"}, {"id": "Beta"}]}),
                    ),
                ),
                record("s", "d", 2, result("k0", "bash", service("ship"))),
            ],
        );
        let store = home.store(Harness::Omp, None);
        let first = read(&store, "f1", None, None);

        let jobs = |ids: &[&str]| -> Value {
            ids.iter()
                .map(|id| json!({"id": id, "type": "bash", "status": "running"}))
                .collect()
        };
        home.append(
            &file,
            &[
                record("e", "s", 10, calls(&[("k3", "wait", none.clone())])),
                record(
                    "f",
                    "e",
                    11,
                    result(
                        "k3",
                        "wait",
                        json!({"op": "wait", "jobs": jobs(&["bg_1", "Beta", "bg_9", "Alpha", "bg_1"])}),
                    ),
                ),
            ],
        );
        let on = read(&store, "f1", None, Some(&first.cursor));
        let waited = |events: &[Event], call: &str| {
            events.iter().find_map(|event| match event {
                Event::CallEnded { id, waited, .. } if id == call => Some(waited.clone()),
                _ => None,
            })
        };
        let named =
            |calls: &[&str]| Some(calls.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>());
        assert_eq!(
            waited(&on.events, "k3"),
            named(&["k1", "k2", "k0"]),
            "its jobs in the order listed, then the service it did not list"
        );
        assert_eq!(
            waited(&first.events, "k2"),
            named(&[]),
            "a call that started jobs waited on none"
        );

        // `ship` is killed, `web` starts and exits while the next wait runs; the wait after
        // that began with nothing running.
        let exited = millis("2026-10-01T13:21:20Z").unwrap() + 500;
        let gone = json!({"type": "custom_message", "customType": "launch-completion",
            "id": "l", "parentId": "j", "timestamp": "2026-10-01T13:21:21Z",
            "content": "Supervised process web failed with exit code 1.",
            "details": {"daemons": [{"name": "web", "state": "failed", "exitedAt": exited}]}})
        .to_string();
        home.append(
            &file,
            &[
                record(
                    "g",
                    "f",
                    12,
                    calls(&[
                        ("k4", "write", json!({"path": "proc://ship/kill"})),
                        ("k6", "bash", json!({"name": "web"})),
                    ]),
                ),
                record("h", "g", 13, result("k4", "write", none.clone())),
                record("i", "h", 13, result("k6", "bash", service("web"))),
                record("j", "i", 20, calls(&[("k7", "wait", none.clone())])),
                gone,
                record(
                    "m",
                    "l",
                    22,
                    result("k7", "wait", json!({"op": "wait", "jobs": []})),
                ),
                record("n", "m", 30, calls(&[("k8", "wait", none.clone())])),
                record(
                    "o",
                    "n",
                    31,
                    result("k8", "wait", json!({"op": "wait", "jobs": []})),
                ),
            ],
        );
        let end = read(&store, "f1", None, Some(&on.cursor));
        assert_eq!(waited(&end.events, "k7"), named(&["k6"]));
        assert_eq!(waited(&end.events, "k8"), named(&[]));
    }

    /// A failed result as omp wrote it.
    fn refused(tool: &str, said: &str, details: Value) -> Value {
        json!({"role": "toolResult", "toolCallId": "k", "toolName": tool, "isError": true,
            "content": [{"type": "text", "text": said}], "details": details})
    }

    fn error(message: &Value) -> Option<String> {
        let said = texts(message.get("content"));
        said_error(
            Harness::Omp,
            Path::new("/nonexistent/t.jsonl"),
            message,
            &said,
        )
    }

    #[test]
    fn a_failed_shell_call_says_what_its_trace_kept_whole() {
        let long = "x".repeat(900);
        let cut = format!("{}…", "x".repeat(767));
        let said = format!(
            "{cut}\nerror: no\n\n\nWall time: 3.48 seconds\n\nCommand exited with code 1\n\n[Some lines truncated to 768 bytes. Use artifact://9:raw:1-1 to read line 1 whole]"
        );
        // Out of order, on two streams.
        let details = json!({"exitCode": 1, "trace": {"history": [
            {"seq": 40, "kind": "Output", "fd": 2, "text": "error: no\n"},
            {"seq": 7, "kind": "CmdStart"},
            {"seq": 20, "kind": "Output", "fd": 1, "text": format!("{long}\n")},
        ]}});
        assert_eq!(
            error(&refused("bash", &said, details)),
            Some(format!("{long}\nerror: no"))
        );
        // The trace keeps only the newest of a long run: a line of the result it no longer
        // holds stays, and only the cut lines it holds are made whole.
        let first = r#"{"error":"invalid","why":"no","next":"fix it","steery":"7.1.0"}"#;
        let said = format!(
            "{first}\n…40000 lines…\n{cut}\n\nCommand exited with code 4\n\n[Some lines truncated to 768 bytes. Use artifact://9:raw:3-3 to read line 3 whole]"
        );
        let newest = json!({"trace": {"history": [
            {"seq": 900, "kind": "Output", "fd": 1, "text": format!("crate-13233\n{long}\n")},
        ]}});
        assert_eq!(
            error(&refused("bash", &said, newest)),
            Some(format!("{first}\n…40000 lines…\n{long}"))
        );
    }

    #[test]
    fn a_failed_shell_call_reads_the_whole_output_omp_kept_aside() {
        let root = std::env::temp_dir().join(format!("pi-kept-{}", std::process::id()));
        let session = root.join("2026-11-24T00-00-00-000Z_s");
        std::fs::create_dir_all(&session).expect("a session folder");
        let refusal = r#"{"error":"invalid","why":"no","next":"fix it","steery":"7.1.0"}"#;
        let whole: String = (1..=20_000)
            .map(|n| format!("{n}\n"))
            .chain([format!("{refusal}\n")])
            .chain((1..=20_000).map(|n| format!("{n}\n")))
            .collect();
        std::fs::write(session.join("30.bash.log"), &whole).expect("the artifact");
        // omp kept the two ends of the result; the refusal was in the middle it left out.
        let said = "1\n2\n…\n19999\n20000\n\nCommand exited with code 1";
        let message = refused(
            "bash",
            said,
            json!({"meta": {"truncation": {"direction": "middle", "artifactId": "30"}}}),
        );
        let lead = root.join("2026-11-24T00-00-00-000Z_s.jsonl");
        let error = said_error(Harness::Omp, &lead, &message, said).expect("an error");
        assert!(error.contains(refusal), "the lead reads its own artifact");
        assert_eq!(error.lines().count(), 40_001);
        // A sub-agent's transcript sits in the lead's folder, with the lead's artifacts.
        let sub = session.join("Checker.jsonl");
        let error = said_error(Harness::Omp, &sub, &message, said).expect("an error");
        assert!(
            error.contains(refusal),
            "a sub-agent reads the lead's artifact"
        );
        let deeper = session.join("Group").join("Group.Checker.jsonl");
        let error = said_error(Harness::Omp, &deeper, &message, said).expect("an error");
        assert!(
            error.contains(refusal),
            "so does a sub-agent's own sub-agent"
        );
        // A filter's shorter form reads the original it kept.
        std::fs::write(session.join("31.bash-original.log"), "raw\nboom\n").expect("original");
        let message = refused(
            "bash",
            "boom",
            json!({"meta": {"minimized": {"artifactId": "31"}}}),
        );
        assert_eq!(
            said_error(Harness::Omp, &lead, &message, "boom").as_deref(),
            Some("raw\nboom")
        );
        // An id that is no file name reads nothing, and the text stands.
        let message = refused(
            "bash",
            "boom",
            json!({"meta": {"truncation": {"artifactId": "../x"}}}),
        );
        assert_eq!(
            said_error(Harness::Omp, &lead, &message, "boom").as_deref(),
            Some("boom")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_long_output_keeps_its_two_ends_in_whole_lines() {
        let path = std::env::temp_dir().join(format!("pi-ends-{}.log", std::process::id()));
        std::fs::write(&path, "aaaa\nbbbb\ncccc\ndddd\neeee\n").expect("a file");
        assert_eq!(
            ends(&path, 100).as_deref(),
            Some("aaaa\nbbbb\ncccc\ndddd\neeee\n")
        );
        assert_eq!(ends(&path, 14).as_deref(), Some("aaaa\n…\neeee\n"));
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_failed_shell_call_without_a_trace_loses_omps_notes_or_is_cut() {
        let said = "boom\n\n\nWall time: 1.50 seconds\n\nCommand exited with code 2";
        assert_eq!(
            error(&refused("bash", said, json!({}))),
            Some("boom".to_owned())
        );
        let silent = "(no output)\n\nCommand exited with code 1";
        assert_eq!(
            error(&refused("bash", silent, json!({}))),
            Some("Command exited with code 1".to_owned())
        );
        let cut = "a…\n\n\nCommand exited with code 3\n\n[Some lines truncated to 768 bytes. Use artifact://1:raw:1-1 to read line 1 whole]";
        assert_eq!(
            error(&refused("bash", cut, json!({}))),
            Some("a…".to_owned()),
            "a line cut with no whole copy stays as omp cut it"
        );
    }

    #[test]
    fn a_failed_mcp_call_through_a_device_says_the_tools_words() {
        let raw = "HTTP 400: value is longer than 120 characters at /text (invalid)";
        let details = json!({"xdev": {"tool": "mcp__steery_sessions_describe", "inner": {
            "isError": true, "mcpToolName": "sessions_describe",
            "rawContent": [{"type": "text", "text": raw}]}}});
        // The device's text is cut, the raw content is not.
        let said = format!(
            "Error: {}…\n\n[Some lines truncated to 768 bytes. Use artifact://3:raw:1-1]",
            &raw[..20]
        );
        assert_eq!(
            error(&refused("write", &said, details)),
            Some(raw.to_owned())
        );
        let said = format!("Error: {raw}");
        let bare = json!({"xdev": {"tool": "mcp__steery_sessions_describe"}});
        assert_eq!(error(&refused("write", &said, bare)), Some(raw.to_owned()));
        let direct = json!({"serverName": "steery", "isError": true,
            "rawContent": [{"type": "text", "text": raw}]});
        assert_eq!(
            error(&refused("mcp__steery_sessions_describe", &said, direct)),
            Some(raw.to_owned())
        );
    }

    #[test]
    fn refused_arguments_keep_the_validation_lines_and_drop_the_echo() {
        let said = "Invalid args for xd://mcp__steery_sessions_describe: Validation failed for tool \"mcp__steery_sessions_describe\":\n  - work: must be one of the allowed enum values\n\nReceived arguments:\n{\n  \"original\": {}\n}\n\n# mcp__steery_sessions_describe — docs";
        let kept = "Invalid args for xd://mcp__steery_sessions_describe: Validation failed for tool \"mcp__steery_sessions_describe\":\n  - work: must be one of the allowed enum values";
        let device = json!({"xdev": {"tool": "mcp__steery_sessions_describe"}});
        assert_eq!(
            error(&refused("write", said, device)),
            Some(kept.to_owned())
        );
        let direct =
            "Validation failed for tool \"t\":\n  - work: is required\n\nReceived arguments:\n{}";
        assert_eq!(
            error(&refused(
                "mcp__t",
                direct,
                json!({"isError": true, "error": "x"})
            )),
            Some("Validation failed for tool \"t\":\n  - work: is required".to_owned())
        );
        // A long argument omp cut in its echo leaves what is kept whole, and the echo out.
        let cut = format!(
            "{}{}…\n\n[Some lines truncated to 768 bytes. Use artifact://3:raw:5-5 to read line 5 whole]",
            &said[..said.find("\n\nReceived arguments:").unwrap() + 22],
            "x".repeat(760)
        );
        let device = json!({"xdev": {"tool": "mcp__steery_sessions_describe"}});
        assert_eq!(
            error(&refused("write", &cut, device)),
            Some(kept.to_owned())
        );
    }

    #[test]
    fn other_failures_say_their_text_and_pi_says_it_as_it_is() {
        let said = "Path '/x' not found";
        assert_eq!(
            error(&refused("read", said, json!({}))),
            Some(said.to_owned())
        );
        let message = refused("bash", "Error: cannot index\n", json!({}));
        assert_eq!(
            said_error(
                Harness::Pi,
                Path::new("/nonexistent/t.jsonl"),
                &message,
                "Error: cannot index\n"
            ),
            Some("Error: cannot index".to_owned())
        );
    }

    #[test]
    fn pi_bash_errors_recover_full_output_and_strip_truncation_banners() {
        let dir = std::env::temp_dir().join(format!("pi-bash-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let full = dir.join("pi-bash-full.log");
        std::fs::write(&full, "line 1: root cause\nline 2: details\n").unwrap();
        let truncated = format!(
            "line 2: details\n\n[Showing lines 2-2 of 2 (50KB limit). Full output: {}]\n\nCommand exited with code 1",
            full.display()
        );
        let message = refused(
            "bash",
            &truncated,
            json!({"fullOutputPath": full.display().to_string()}),
        );
        assert_eq!(
            said_error(
                Harness::Pi,
                Path::new("/nonexistent/t.jsonl"),
                &message,
                &truncated
            ),
            Some("line 1: root cause\nline 2: details".to_owned())
        );
        // When the temp file is gone, the truncation banner and exit footer are still stripped.
        std::fs::remove_file(&full).unwrap();
        assert_eq!(
            said_error(
                Harness::Pi,
                Path::new("/nonexistent/t.jsonl"),
                &message,
                &truncated
            ),
            Some("line 2: details".to_owned())
        );
        // A bash error with no output keeps its exit status.
        let empty = "(no output)\n\nCommand exited with code 2";
        let empty_msg = refused("bash", empty, json!({}));
        assert_eq!(
            said_error(
                Harness::Pi,
                Path::new("/nonexistent/t.jsonl"),
                &empty_msg,
                empty
            ),
            Some("Command exited with code 2".to_owned())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = dir.join("outside-secret.log");
            std::fs::write(&outside, "secret outside artifact\n").unwrap();
            std::fs::create_dir_all(dir.join("t")).unwrap();
            let sym_log = dir.join("t/sym99.bash.log");
            symlink(&outside, &sym_log).unwrap();
            assert_eq!(ends(&sym_log, KEPT_OUTPUT), None);
            let sym_msg = refused(
                "bash",
                "truncated",
                json!({"meta": {"truncation": {"artifactId": "sym99"}}}),
            );
            assert_eq!(
                kept_output(&dir.join("t.jsonl"), sym_msg.get("details")),
                None
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_call_ends_with_its_error_only_where_it_failed_and_the_protocol_has_it() {
        let home = Home::new("call-error");
        let fail = json!({"type": "message", "id": "c", "parentId": "a", "timestamp": "2026-10-01T13:19:37Z",
            "message": refused("read", "Path '/x' not found", json!({}))}).to_string();
        let fine = json!({"type": "message", "id": "d", "parentId": "c", "timestamp": "2026-10-01T13:19:38Z",
            "message": {"role": "toolResult", "toolCallId": "k2", "toolName": "read",
                "content": [{"type": "text", "text": "fine"}]}}).to_string();
        home.write(FILED, &[SESSION, ASKED, fail.as_str(), fine.as_str()]);
        let store = home.store(Harness::Omp, None);
        let said = read(&store, "f1", None, None).events;
        let errors = |events: &[Event]| -> Vec<(bool, Option<String>)> {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::CallEnded { ok, error, .. } => Some((*ok, error.clone())),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            errors(&said),
            vec![
                (false, Some("Path '/x' not found".to_owned())),
                (true, None)
            ]
        );
    }
}
