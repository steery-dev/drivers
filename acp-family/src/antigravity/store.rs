//! Antigravity's conversations: a row each in `<root>/conversation_summaries.db` (its id,
//! title, workspaces, when it last changed, and, for a sub-agent's run, the conversation
//! that started it), a folder each in `<root>/brain/<id>/` that holds its transcript, and a
//! step database each, `<root>/conversations/<id>.db` ([`super::steps`]).
//! Antigravity holds the database open in WAL mode as it runs; the driver opens it read
//! only.
//!
//! The transcript does not say whether a person was at it: a headless run's prompt is a
//! `USER_INPUT` step like a typed one. Antigravity's terminal writes each prompt a person
//! typed to `<root>/history.jsonl`, and a run with `-p` writes none. A prompt there names
//! its conversation, except the first prompt of a new one, which names only its folder and
//! time; that conversation is the one in the folder whose first step came within
//! [`FIRST_STEP`] of it. A conversation that a turn this driver ran opened has an empty file
//! of its id in `<root>/steery/driven/` ([`drove`]), as an ACP session writes no history. A
//! conversation a person typed into or drove is listed, any other is excluded, and a
//! sub-agent's run is listed under its lead, never on its own.
//!
//! While interactive Antigravity runs a conversation, it holds an exclusive `flock` on
//! `<root>/presence/<id>.lock`, and releases it when it ends; the file stays. Headless
//! `agy acp` creates no presence lock, so a turn this driver runs holds a shared `flock` on
//! `<root>/steery/running/<id>.lock` ([`hold`]) until the turn closes. A sub-agent's run has
//! no lock of its own: it runs while its lead does and until its metadata marks it killed.

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;
use steery_sdk::wire::harness::{
    Event, Events, Failure, List, Listed, Locate, Located, Read, Session, SubAgent, TurnState,
};
use steery_sdk::{Error, refusal};

use super::events;

const DATABASE: &str = "conversation_summaries.db";
const HISTORY: &str = "history.jsonl";
const PRESENCE: &str = "presence";
pub(super) const BRAIN: &str = "brain";
pub(super) const TRANSCRIPT: &str = ".system_generated/logs/transcript_full.jsonl";
const SUBAGENTS: &str = ".system_generated/subagents";
/// The folder of the conversations' step databases.
const STEPS: &str = "conversations";

/// The folder of the conversations that a turn this driver ran opened.
const DRIVEN: &str = "steery/driven";
/// The folder of the liveness locks held by turns this driver is running.
const RUNNING: &str = "steery/running";
/// How many opening transcript lines [`head`] scans past injected hook steps to find the
/// first prompt or sub-agent task.
const HEAD_LINES: usize = 32;

/// How far after a typed prompt its new conversation's first step may come. The terminal
/// writes the prompt to its history before it opens the conversation: 0.7 s before, as
/// recorded.
const FIRST_STEP: u64 = 30_000;

/// How deep sub-agents that start sub-agents are followed.
pub(super) const DEPTH: usize = 4;

const COLUMNS: &str = "conversation_id, title, last_modified_time, workspace_uris, \
     parent_conversation_id, agent_name";

/// Antigravity's conversations under its root.
#[derive(Clone)]
pub struct Store {
    root: PathBuf,
}

/// One row of the database.
struct Row {
    id: String,
    title: String,
    modified: Option<u64>,
    cwd: Option<PathBuf>,
    parent: String,
    agent: String,
}

/// What was read of the root at one call.
struct Index {
    rows: BTreeMap<String, Row>,
    /// The conversations a person typed into.
    typed: HashSet<String>,
    complete: bool,
}

/// A prompt a person typed, as the terminal kept it.
#[derive(Deserialize)]
struct Typed {
    timestamp: u64,
    workspace: Option<PathBuf>,
    #[serde(rename = "conversationId")]
    conversation: Option<String>,
}

/// What the first step of a transcript says.
#[derive(Default)]
struct Head {
    started: Option<u64>,
    prompt: Option<String>,
    /// A sub-agent's task: the message its lead sent it.
    task: Option<String>,
}

/// What `brain/<lead>/.system_generated/subagents/<child>.json` says of a sub-agent.
#[derive(Default)]
struct SubAgentMeta {
    role: Option<String>,
    type_name: Option<String>,
    killed: bool,
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
        }
    }

    /// `sessions/list`.
    pub fn list(&self, list: List) -> Listed {
        let index = self.index();
        let mut sessions = Vec::new();
        let mut excluded = Vec::new();
        for row in index.rows.values().filter(|row| row.parent.is_empty()) {
            if index.typed.contains(&row.id) {
                sessions.push(self.session(&index, row));
            } else {
                excluded.push(row.id.clone());
            }
        }
        sessions.retain(|session| {
            list.seen_since
                .is_none_or(|since| session.updated_at >= since)
        });
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Listed {
            sessions,
            excluded,
            complete: index.complete,
            cursor: None,
            after: None,
            gone: Vec::new(),
        }
    }

    /// `sessions/locate`.
    pub fn locate(&self, locate: Locate) -> Result<Located, Error> {
        let index = self.index();
        let row = index.listed(&locate.external_id)?;
        Ok(Located {
            session: self.session(&index, row),
        })
    }

    /// `sessions/read`.
    pub fn read(&self, read: Read) -> Result<Events, Error> {
        let index = self.index();
        let lead = index.listed(&read.external_id)?;
        let (id, settle) = match &read.sub_agent {
            None => {
                let settle = if self.driven_running(&lead.id) {
                    events::Settle::Hold
                } else if self.presence_running(&lead.id) {
                    events::Settle::WhenStill {
                        activity: self.activity(&index, &lead.id),
                    }
                } else {
                    events::Settle::Ended
                };
                (&lead.id, settle)
            }
            Some(child) => {
                let row = index
                    .descendants(&lead.id)
                    .into_iter()
                    .find(|row| &row.id == child)
                    .ok_or_else(|| not_found(child))?;
                let meta = self.subagent_meta(&row.parent, &row.id);
                let settle = if !self.running(&lead.id) || meta.killed {
                    events::Settle::Ended
                } else if self.has_active_descendant(&index, &row.id) {
                    events::Settle::WhenStill {
                        activity: self.activity(&index, &row.id),
                    }
                } else {
                    events::Settle::SubAgent
                };
                (&row.id, settle)
            }
        };
        let steps = self.steps(id);
        events::read(
            &self.transcript(id),
            Some(&steps),
            read.cursor.as_deref(),
            read.tail,
            settle,
        )
    }

    pub(super) fn transcript(&self, id: &str) -> PathBuf {
        self.root.join(BRAIN).join(id).join(TRANSCRIPT)
    }

    /// The step database of the conversation `id`.
    pub(super) fn steps(&self, id: &str) -> PathBuf {
        self.root.join(STEPS).join(format!("{id}.db"))
    }

    /// Why the newest turn of the conversation `id` failed, as its transcript's newest steps
    /// and its step database say; none where it did not fail. The turn is read as ended.
    pub(super) fn failure(&self, id: &str) -> Option<Failure> {
        let read = events::read(
            &self.transcript(id),
            Some(&self.steps(id)),
            None,
            Some(u64::MAX),
            events::Settle::Ended,
        )
        .ok()?;
        match read
            .events
            .into_iter()
            .rev()
            .find(|event| matches!(event, Event::TurnEnded { .. }))?
        {
            Event::TurnEnded {
                state: TurnState::Failed,
                failure,
                ..
            } => failure,
            _ => None,
        }
    }

    /// The presence lock of the conversation `id`, which an interactive Antigravity window holds.
    pub(super) fn lock(&self, id: &str) -> PathBuf {
        self.root.join(PRESENCE).join(format!("{id}.lock"))
    }

    /// The liveness lock of the conversation `id`, which a turn this driver runs holds.
    pub(super) fn driven_lock(&self, id: &str) -> PathBuf {
        self.root.join(RUNNING).join(format!("{id}.lock"))
    }

    /// Whether an interactive Antigravity window holds `presence/<id>.lock`.
    pub(super) fn presence_running(&self, id: &str) -> bool {
        let Ok(file) = File::open(self.lock(id)) else {
            return false;
        };
        held(&file)
    }

    /// Whether a turn this driver runs holds `steery/running/<id>.lock`.
    pub(super) fn driven_running(&self, id: &str) -> bool {
        let Ok(file) = File::open(self.driven_lock(id)) else {
            return false;
        };
        held_shared(&file)
    }

    /// Whether Antigravity runs the conversation `id`, interactively or through a driven turn.
    pub(super) fn running(&self, id: &str) -> bool {
        self.presence_running(id) || self.driven_running(id)
    }

    /// Newest transcript modification time across `id` and all of its descendants.
    fn activity(&self, index: &Index, id: &str) -> Option<SystemTime> {
        std::iter::once(self.transcript(id))
            .chain(
                index
                    .descendants(id)
                    .into_iter()
                    .map(|row| self.transcript(&row.id)),
            )
            .filter_map(|path| std::fs::metadata(path).ok()?.modified().ok())
            .max()
    }

    /// Whether any descendant of `id` wrote to its transcript within [`events::SETTLE`].
    fn has_active_descendant(&self, index: &Index, id: &str) -> bool {
        let now = SystemTime::now();
        index.descendants(id).into_iter().any(|row| {
            std::fs::metadata(self.transcript(&row.id))
                .ok()
                .and_then(|meta| meta.modified().ok())
                .and_then(|at| now.duration_since(at).ok())
                .is_some_and(|age| age < events::SETTLE)
        })
    }

    /// Role, type name, and state recorded in `brain/<lead>/.system_generated/subagents/<child>.json`.
    fn subagent_meta(&self, lead_id: &str, child_id: &str) -> SubAgentMeta {
        let path = self
            .root
            .join(BRAIN)
            .join(lead_id)
            .join(SUBAGENTS)
            .join(format!("{child_id}.json"));
        let Ok(bytes) = std::fs::read(path) else {
            return SubAgentMeta::default();
        };
        let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
            return SubAgentMeta::default();
        };
        let field = |pointer: &str| {
            doc.pointer(pointer)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        SubAgentMeta {
            role: field("/subagentDescriptor/role"),
            type_name: field("/subagentDescriptor/typeName"),
            killed: doc["state"].as_str() == Some("SUBAGENT_STATE_KILLED"),
        }
    }

    /// The folder the conversation `id` ran in, where the database names one.
    pub(super) fn folder(&self, id: &str) -> Result<Option<PathBuf>, Error> {
        let rows = self.rows().map_err(|error| {
            Error::refused(
                refusal::REFUSED,
                format!("cannot read Antigravity's {DATABASE}: {error}"),
            )
        })?;
        Ok(rows
            .into_iter()
            .find(|row| row.id == id)
            .and_then(|row| row.cwd))
    }

    fn session(&self, index: &Index, row: &Row) -> Session {
        let transcript = self.transcript(&row.id);
        let head = head(&transcript);
        let updated_at = [row.modified, events::changed(&transcript), head.started]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or_default();
        Session {
            external_id: row.id.clone(),
            cwd: row.cwd.clone(),
            title: Some(row.title.clone())
                .filter(|title| !title.trim().is_empty())
                .or(head.prompt),
            created_at: head.started,
            updated_at,
            transcripts: vec![transcript],
            parent: None,
            app: false,
            sub_agents: self.sub_agents(index, row),
        }
    }

    /// The sub-agents of a conversation, and in turn theirs, each named by the call of its
    /// lead that started it.
    fn sub_agents(&self, index: &Index, row: &Row) -> Vec<SubAgent> {
        let mut found = Vec::new();
        let mut leads = vec![(None, row)];
        for _ in 0..DEPTH {
            let mut next = Vec::new();
            for (lead, lead_row) in leads {
                let children: Vec<&Row> = index
                    .rows
                    .values()
                    .filter(|child| child.parent == lead_row.id)
                    .collect();
                if children.is_empty() {
                    continue;
                }
                let started = self.started(&lead_row.id);
                for child in children {
                    let transcript = self.transcript(&child.id);
                    let head = head(&transcript);
                    let call = started.get(&child.id);
                    let meta = self.subagent_meta(&lead_row.id, &child.id);
                    let name = meta
                        .role
                        .or(meta.type_name)
                        .or_else(|| Some(child.agent.clone()).filter(|name| !name.is_empty()));
                    found.push(SubAgent {
                        external_id: child.id.clone(),
                        lead: lead.clone(),
                        name,
                        task: head.task,
                        started_at: call.map(|(at, _)| *at).or(head.started),
                        started_by: call.map(|(_, id)| id.clone()),
                        transcripts: vec![transcript],
                    });
                    next.push((Some(child.id.clone()), child));
                }
            }
            leads = next;
        }
        found
    }

    /// The sub-agents that a conversation's calls started: when, and by which call.
    /// Paginates across batches so sub-agents spawned past 4 MiB keep their lineage.
    fn started(&self, id: &str) -> BTreeMap<String, (u64, String)> {
        let path = self.transcript(id);
        let mut cursor: Option<String> = None;
        let mut out = BTreeMap::new();
        loop {
            let Ok(batch) = events::read(&path, None, cursor.as_deref(), None, events::Settle::Hold)
            else {
                break;
            };
            for event in batch.events {
                if let Event::SubAgent {
                    at,
                    external_id,
                    call: Some(call),
                    ..
                } = event
                {
                    out.insert(external_id, (at, call));
                }
            }
            if !batch.more || cursor.as_deref() == Some(batch.cursor.as_str()) {
                break;
            }
            cursor = Some(batch.cursor);
        }
        out
    }

    fn index(&self) -> Index {
        let (rows, complete) = match self.rows() {
            Ok(rows) => (rows, true),
            Err(_) => (Vec::new(), false),
        };
        let rows: BTreeMap<String, Row> =
            rows.into_iter().map(|row| (row.id.clone(), row)).collect();
        let typed = self.typed(&rows);
        Index {
            rows,
            typed,
            complete,
        }
    }

    /// Every row; none where Antigravity has not made the database yet.
    fn rows(&self) -> rusqlite::Result<Vec<Row>> {
        let path = self.root.join(DATABASE);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_secs(2))?;
        let mut statement = db.prepare(&format!("select {COLUMNS} from conversation_summaries"))?;
        statement
            .query_map([], |row| {
                let text = |i| {
                    row.get::<_, Option<String>>(i)
                        .map(Option::unwrap_or_default)
                };
                Ok(Row {
                    id: text(0)?,
                    title: text(1)?,
                    modified: sqlite_millis(&text(2)?),
                    cwd: serde_json::from_str::<Vec<String>>(&text(3)?)
                        .ok()
                        .and_then(|uris| uris.first().and_then(|uri| path_of(uri))),
                    parent: text(4)?,
                    agent: text(5)?,
                })
            })?
            .collect()
    }

    /// The conversations that `history.jsonl` says a person typed into, and those a turn
    /// this driver ran opened.
    fn typed(&self, rows: &BTreeMap<String, Row>) -> HashSet<String> {
        let mut typed: HashSet<String> = std::fs::read_dir(self.root.join(DRIVEN))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .collect();
        let Ok(file) = File::open(self.root.join(HISTORY)) else {
            return typed;
        };
        let mut firsts = Vec::new();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(prompt) = serde_json::from_str::<Typed>(&line) else {
                continue;
            };
            match prompt.conversation {
                Some(id) => {
                    typed.insert(id);
                }
                None => firsts.push(prompt),
            }
        }
        if firsts.is_empty() {
            return typed;
        }
        let started: Vec<(&Row, u64)> = rows
            .values()
            .filter(|row| row.parent.is_empty())
            .filter_map(|row| Some((row, head(&self.transcript(&row.id)).started?)))
            .collect();
        for prompt in firsts {
            // The transcript's times are whole seconds; the prompt's are milliseconds.
            let from = prompt.timestamp - prompt.timestamp % 1000;
            let nearest = started
                .iter()
                .filter(|(row, at)| {
                    row.cwd == prompt.workspace && (from..=from + FIRST_STEP).contains(at)
                })
                .min_by_key(|(_, at)| *at);
            if let Some((row, _)) = nearest {
                typed.insert(row.id.clone());
            }
        }
        typed
    }
}

impl Index {
    /// A conversation a person typed into, by its id.
    fn listed(&self, id: &str) -> Result<&Row, Error> {
        self.rows
            .get(id)
            .filter(|row| row.parent.is_empty() && self.typed.contains(id))
            .ok_or_else(|| not_found(id))
    }

    /// The sub-agents' runs under a conversation, to [`DEPTH`].
    fn descendants(&self, id: &str) -> Vec<&Row> {
        let mut found = Vec::new();
        let mut leads = vec![id.to_owned()];
        for _ in 0..DEPTH {
            let children: Vec<&Row> = self
                .rows
                .values()
                .filter(|row| leads.contains(&row.parent))
                .collect();
            leads = children.iter().map(|row| row.id.clone()).collect();
            found.extend(children);
        }
        found
    }
}

/// What the opening steps of a transcript say: when it began, the person's first prompt, or
/// the message a lead sent its sub-agent (`... content=<task>` inside `<SYSTEM_MESSAGE>`).
/// Scans past any `SessionStart` (`SYSTEM_SDK`) steps that hooks inject at line 0.
fn head(transcript: &Path) -> Head {
    let Ok(file) = File::open(transcript) else {
        return Head::default();
    };
    let mut head = Head::default();
    for line in BufReader::new(file)
        .lines()
        .take(HEAD_LINES)
        .map_while(Result::ok)
    {
        let Ok(step) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if head.started.is_none() {
            head.started = step["created_at"].as_str().and_then(events::millis);
        }
        let content = step["content"].as_str().unwrap_or_default();
        match step["type"].as_str() {
            Some("USER_INPUT") => {
                head.prompt = events::title(content);
                break;
            }
            Some("SYSTEM_MESSAGE") if step["source"].as_str() != Some("SYSTEM_SDK") => {
                if let Some(task) = subagent_task(content) {
                    head.task = Some(task);
                    break;
                }
            }
            Some("PLANNER_RESPONSE" | "GENERIC") => break,
            _ => {}
        }
    }
    head
}

/// First non-empty line of a lead's sub-agent message (`... content=<task>`),
/// sanitized and bounded to Steery's wire limit.
fn subagent_task(content: &str) -> Option<String> {
    let (_, task) = content.split_once(" content=")?;
    let task = task.split("\n</SYSTEM_MESSAGE>").next().unwrap_or(task);
    steery_driver_common::wire::first_line(task, steery_driver_common::wire::SUB_AGENT_TASK)
}

/// Whether a process holds an exclusive `flock` on `file`.
#[cfg(unix)]
fn held(file: &File) -> bool {
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is open for the call; a lock taken is released before it returns.
    unsafe {
        if libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) == 0 {
            libc::flock(fd, libc::LOCK_UN);
            false
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
        }
    }
}

/// Whether any process holds a shared `flock` on `file` ([`hold`]).
#[cfg(unix)]
fn held_shared(file: &File) -> bool {
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is open for the call; a lock taken is released before it returns.
    unsafe {
        if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
            libc::flock(fd, libc::LOCK_UN);
            false
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
        }
    }
}

#[cfg(not(unix))]
fn held(_: &File) -> bool {
    false
}

#[cfg(not(unix))]
fn held_shared(_: &File) -> bool {
    false
}

/// The path of a `file://` URI, its `%XX` escapes decoded.
fn path_of(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(path.len());
    let mut i = 0;
    while i < path.len() {
        let escaped = (path[i] == b'%')
            .then(|| path.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                i += 3;
            }
            None => {
                bytes.push(path[i]);
                i += 1;
            }
        }
    }
    Some(PathBuf::from(String::from_utf8(bytes).ok()?))
}

/// Milliseconds since 1970 of the database's `2026-11-11 12:34:40.610326+00:00`.
fn sqlite_millis(at: &str) -> Option<u64> {
    let at = chrono::DateTime::parse_from_str(at, "%Y-%m-%d %H:%M:%S%.f%:z").ok()?;
    u64::try_from(at.timestamp_millis()).ok()
}

fn not_found(id: &str) -> Error {
    Error::refused(
        refusal::NOT_FOUND,
        format!("Antigravity keeps no conversation `{id}` that a person typed into or drove here"),
    )
}

/// Mark the conversation `id` as one a turn this driver ran opened ([`DRIVEN`]).
pub(super) fn drove(root: &Path, id: &str) -> std::io::Result<()> {
    let driven = root.join(DRIVEN);
    std::fs::create_dir_all(&driven)?;
    File::create(driven.join(id)).map(drop)
}

/// Hold a shared `flock` on `<root>/steery/running/<id>.lock` for the duration of a driven
/// turn so `sessions/read` knows the conversation and its sub-agents are live even though
/// `agy acp` creates no `<root>/presence/<id>.lock`. Dropping the returned `File` (or process
/// exit) releases the lock in the kernel.
pub(super) fn hold(root: &Path, id: &str) -> std::io::Result<File> {
    if id.is_empty() || id.starts_with('.') || id.contains('/') || id.contains('\\') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Antigravity conversation id `{id}`"),
        ));
    }
    let dir = root.join(RUNNING);
    std::fs::create_dir_all(&dir)?;
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(format!("{id}.lock")))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `file` is open; blocking `LOCK_SH` waits out any microsecond `LOCK_EX | LOCK_NB`
        // probe in `held_shared` instead of silently dropping the turn liveness lock.
        loop {
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) } == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EINTR) {
                return Err(err);
            }
        }
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::events::INVOKE_SUBAGENT;
    use super::*;
    use steery_sdk::wire::harness::{Event, TurnState, Voice};

    fn root(scene: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("fixtures/antigravity")
            .join(scene)
            .join(".gemini/antigravity-cli")
    }

    fn read(store: &Store, id: &str, sub_agent: Option<&str>) -> Events {
        store
            .read(Read {
                external_id: id.into(),
                sub_agent: sub_agent.map(str::to_owned),
                cursor: None,
                tail: None,
            })
            .unwrap()
    }

    fn ends(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::TurnEnded { state, failure, .. } => Some(match failure {
                    Some(failure) => format!("{state:?} {:?}", failure.kind),
                    None => format!("{state:?}"),
                }),
                _ => None,
            })
            .collect()
    }

    fn said(events: &[Event], voice: Voice) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Words { voice: v, text, .. } if *v == voice => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn typed_conversations_list_and_read_as_antigravity_wrote_them() {
        // The terminal's two prompts: the first names only its folder and time.
        let store = Store::new(&root("tui"));
        let listed = store.list(List::default());
        assert!(listed.complete);
        let [session] = listed.sessions.as_slice() else {
            panic!("one conversation: {:?}", listed.sessions);
        };
        assert_eq!(session.external_id, "bafd8265-1a0b-400f-8bc2-857ce6aacee8");
        assert!(
            session
                .cwd
                .as_deref()
                .is_some_and(|cwd| cwd.ends_with("tui/work"))
        );
        let events = read(&store, &session.external_id, None);
        assert_eq!(
            said(&events.events, Voice::Person),
            ["read hello", "second"]
        );
        assert_eq!(ends(&events.events), ["Finished", "Finished"]);

        // A cursor at the end reads nothing again.
        let again = store
            .read(Read {
                external_id: session.external_id.clone(),
                sub_agent: None,
                cursor: Some(events.cursor),
                tail: None,
            })
            .unwrap();
        assert!(again.events.is_empty() && !again.reset);

        // A run with `-p` is no person's: excluded, and not read.
        let store = Store::new(&root("subagent"));
        let listed = store.list(List::default());
        assert!(listed.sessions.is_empty());
        assert_eq!(listed.excluded, ["5fb7d18d-2f7f-4da6-9251-8d7a07ccc995"]);
        assert!(
            store
                .locate(Locate {
                    external_id: listed.excluded[0].clone()
                })
                .is_err()
        );
    }

    #[test]
    fn a_typed_lead_lists_its_sub_agent_and_errors_end_turns() {
        let store = Store::new(&root("tuisub2"));
        let listed = store.list(List::default());
        let [lead] = listed.sessions.as_slice() else {
            panic!("the lead alone: {:?}", listed.sessions);
        };
        let [child] = lead.sub_agents.as_slice() else {
            panic!("one sub-agent: {:?}", lead.sub_agents);
        };
        assert_eq!(child.external_id, "f4c750f6-d77f-4716-a9c9-90f8d6af6d50");
        assert_eq!(child.name.as_deref(), Some("Folder reader"));
        assert_eq!(
            child.task.as_deref(),
            Some("Read hello.txt in the current folder and report its text.")
        );
        let lead_events = read(&store, &lead.external_id, None);
        let started = lead_events.events.iter().find_map(|event| match event {
            Event::CallBegan { call, .. } if call.tool == INVOKE_SUBAGENT => Some(call.id.clone()),
            _ => None,
        });
        assert_eq!(child.started_by, started);
        let events = read(&store, &lead.external_id, Some(&child.external_id));
        assert_eq!(ends(&events.events), ["Finished"]);

        // Five attempts at a rate limit, then Antigravity gave up.
        let events = events::read(
            &root("e429")
                .join("brain/e2677a08-c577-4df5-a216-d009b5e6fd55")
                .join(TRANSCRIPT),
            None,
            None,
            None,
            events::Settle::Ended,
        )
        .unwrap();
        assert_eq!(ends(&events.events), ["Failed RateLimit"]);
        assert!(matches!(
            events.events.last(),
            Some(Event::TurnEnded {
                state: TurnState::Failed,
                ..
            })
        ));
    }

    /// Build a minimal on-disk Antigravity root for testing live ACP locks, sub-agent
    /// metadata/tasks, and quiet-lead settlement without touching real user data.
    struct TempRoot {
        dir: PathBuf,
    }

    impl TempRoot {
        fn new(tag: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("agy-store-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let db = Connection::open(dir.join(DATABASE)).unwrap();
            db.execute(
                "create table conversation_summaries (
                    conversation_id text primary key,
                    title text,
                    last_modified_time text,
                    workspace_uris text,
                    parent_conversation_id text,
                    agent_name text
                )",
                [],
            )
            .unwrap();
            Self { dir }
        }

        fn add_row(&self, id: &str, parent: &str, agent: &str) {
            let db = Connection::open(self.dir.join(DATABASE)).unwrap();
            db.execute(
                "insert into conversation_summaries values (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    id,
                    "Test session",
                    "2026-12-03 10:15:00.000000+00:00",
                    r#"["file:///tmp/work"]"#,
                    parent,
                    agent,
                ],
            )
            .unwrap();
        }

        fn write_transcript(&self, id: &str, lines: &[&str]) -> PathBuf {
            let path = self.dir.join(BRAIN).join(id).join(TRANSCRIPT);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut body = lines.join("\n");
            body.push('\n');
            std::fs::write(&path, body).unwrap();
            path
        }

        fn append_transcript(&self, id: &str, line: &str) {
            use std::io::Write as _;
            let path = self.dir.join(BRAIN).join(id).join(TRANSCRIPT);
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            writeln!(file, "{line}").unwrap();
        }

        fn write_subagent_meta(&self, lead: &str, child: &str, json: &str) {
            let path = self
                .dir
                .join(BRAIN)
                .join(lead)
                .join(SUBAGENTS)
                .join(format!("{child}.json"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, json).unwrap();
        }

        fn backdate(path: &Path, ago: Duration) {
            let at = SystemTime::now() - ago;
            let file = OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(at).unwrap();
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn driven_acp_lock_prevents_subagent_interrupt_splits_and_holds_quiet_lead() {
        let tmp = TempRoot::new("acp-live");
        let lead = "lead-acp-1";
        let child = "child-acp-1";
        drove(&tmp.dir, lead).unwrap();
        tmp.add_row(lead, "", "");
        tmp.add_row(child, lead, "self");
        tmp.write_subagent_meta(
            lead,
            child,
            r#"{"conversationId":"child-acp-1","subagentDescriptor":{"typeName":"self","role":"Slice 1 WASM Migrator"},"state":"SUBAGENT_STATE_ALIVE"}"#,
        );

        let lead_path = tmp.write_transcript(
            lead,
            &[
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-03T10:09:00Z","content":"<USER_REQUEST>\nMigrate crates\n</USER_REQUEST>"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-03T10:11:32Z","content":"Waiting for sub-agents."}"#,
            ],
        );
        // Make lead transcript older than SETTLE (60s) to simulate a 10-minute quiet pause.
        TempRoot::backdate(&lead_path, Duration::from_secs(600));

        tmp.write_transcript(
            child,
            &[
                r#"{"step_index":0,"source":"SYSTEM_SDK","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-03T10:10:26Z","content":"<SYSTEM_MESSAGE>\nThe following system message was injected by a SessionStart hook:\nSteery instructions\n</SYSTEM_MESSAGE>"}"#,
                r#"{"step_index":1,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-03T10:10:28Z","content":"<SYSTEM_MESSAGE>\n[Message] timestamp=2026-12-03T10:10:25Z sender=lead-acp-1 content=Migrate Slice 1 crates to typed errors.\nSecond detail line.\n</SYSTEM_MESSAGE>"}"#,
                r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-03T10:10:30Z","tool_calls":[{"name":"read_file","args":{"Path":"/tmp/a.rs"}}]}"#,
            ],
        );

        let store = Store::new(&tmp.dir);

        // Verify metadata & task extraction past step-0 SessionStart hook.
        let listed = store.list(List::default());
        let [session] = listed.sessions.as_slice() else {
            panic!("expected one driven session: {:?}", listed.sessions);
        };
        let [sub] = session.sub_agents.as_slice() else {
            panic!("expected one sub-agent: {:?}", session.sub_agents);
        };
        assert_eq!(sub.name.as_deref(), Some("Slice 1 WASM Migrator"));
        assert_eq!(
            sub.task.as_deref(),
            Some("Migrate Slice 1 crates to typed errors.")
        );

        // Acquire the driven ACP liveness lock (overlapping second lock also succeeds).
        let lock1 = hold(&tmp.dir, lead).unwrap();
        let lock2 = hold(&tmp.dir, lead).unwrap();
        assert!(store.driven_running(lead));
        assert!(store.running(lead));

        // Lead quiet pause (>60s old Last::Answer) MUST NOT settle while ACP lock is held.
        let lead_read = read(&store, lead, None);
        assert!(
            ends(&lead_read.events).is_empty(),
            "quiet ACP lead must not settle while prompt is open: {:?}",
            lead_read.events
        );

        // Sub-agent mid-turn (Last::Other) across incremental polls emits zero Interrupted ends
        // and only one TurnBegan.
        let poll1 = read(&store, lead, Some(child));
        assert!(ends(&poll1.events).is_empty(), "poll1: {:?}", poll1.events);
        let began1 = poll1
            .events
            .iter()
            .filter(|e| matches!(e, Event::TurnBegan { .. }))
            .count();
        assert_eq!(began1, 1);

        tmp.append_transcript(
            child,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-03T10:10:50Z","content":"ok"}"#,
        );
        let poll2 = store
            .read(Read {
                external_id: lead.into(),
                sub_agent: Some(child.into()),
                cursor: Some(poll1.cursor),
                tail: None,
            })
            .unwrap();
        assert!(ends(&poll2.events).is_empty(), "poll2: {:?}", poll2.events);
        assert!(
            !poll2
                .events
                .iter()
                .any(|e| matches!(e, Event::TurnBegan { .. })),
            "poll2 must not fabricate a resume: {:?}",
            poll2.events
        );

        // Sub-agent writes its final answer (no tool calls) -> settles cleanly as Finished.
        tmp.append_transcript(
            child,
            r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-03T10:11:10Z","content":"Slice 1 done."}"#,
        );
        let poll3 = store
            .read(Read {
                external_id: lead.into(),
                sub_agent: Some(child.into()),
                cursor: Some(poll2.cursor),
                tail: None,
            })
            .unwrap();
        assert_eq!(ends(&poll3.events), ["Finished"]);

        // Dropping only one overlapping lock keeps it running; dropping both ends it.
        drop(lock1);
        assert!(store.driven_running(lead));
        drop(lock2);
        assert!(!store.driven_running(lead));
        assert!(!store.running(lead));

        // Now that the driven turn closed, reading the lead settles its answer as Finished.
        let lead_after = read(&store, lead, None);
        assert_eq!(ends(&lead_after.events), ["Finished"]);
    }

    #[test]
    fn tui_quiet_lead_stays_open_while_subagent_writes_and_role_falls_back() {
        let tmp = TempRoot::new("tui-active-child");
        let lead = "lead-tui-1";
        let child = "child-tui-1";
        drove(&tmp.dir, lead).unwrap();
        tmp.add_row(lead, "", "");
        tmp.add_row(child, lead, "research");
        // Empty role in metadata -> falls back to typeName ("explorer"), then SQLite agent_name.
        tmp.write_subagent_meta(
            lead,
            child,
            r#"{"conversationId":"child-tui-1","subagentDescriptor":{"typeName":"explorer","role":"  "},"state":"SUBAGENT_STATE_ALIVE"}"#,
        );

        let lead_path = tmp.write_transcript(
            lead,
            &[
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-03T10:00:00Z","content":"<USER_REQUEST>\nExplore\n</USER_REQUEST>"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-03T10:01:00Z","content":"Waiting."}"#,
            ],
        );
        TempRoot::backdate(&lead_path, Duration::from_secs(120));

        let child_path = tmp.write_transcript(
            child,
            &[
                r#"{"step_index":0,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-03T10:00:10Z","content":"<SYSTEM_MESSAGE>\n[Message] content=Inspect src\n</SYSTEM_MESSAGE>"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-03T10:02:00Z","tool_calls":[{"name":"read_file","args":{}}]}"#,
            ],
        );

        // Hold an exclusive presence lock like an interactive TUI window.
        let lock_path = tmp.dir.join(PRESENCE).join(format!("{lead}.lock"));
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let presence = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd as _;
            assert_eq!(
                unsafe { libc::flock(presence.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
                0
            );
        }

        let store = Store::new(&tmp.dir);
        let listed = store.list(List::default());
        assert_eq!(
            listed.sessions[0].sub_agents[0].name.as_deref(),
            Some("explorer")
        );

        // Lead is >60s quiet, but child just wrote -> TUI lead must not settle yet.
        let lead_while_child_runs = read(&store, lead, None);
        assert!(ends(&lead_while_child_runs.events).is_empty());

        // Once child goes quiet past SETTLE too, TUI lead settles as Finished.
        TempRoot::backdate(&child_path, Duration::from_secs(120));
        let lead_when_all_still = read(&store, lead, None);
        assert_eq!(ends(&lead_when_all_still.events), ["Finished"]);

        // Killed sub-agent mid-step settles immediately even while TUI presence lock is held.
        tmp.write_subagent_meta(
            lead,
            child,
            r#"{"conversationId":"child-tui-1","subagentDescriptor":{"typeName":"explorer","role":""},"state":"SUBAGENT_STATE_KILLED"}"#,
        );
        let killed_child = read(&store, lead, Some(child));
        assert_eq!(ends(&killed_child.events), ["Interrupted"]);

        drop(presence);
    }

    #[test]
    fn subagent_task_is_bounded_and_hold_survives_concurrent_probes() {
        let long = format!("<SYSTEM_MESSAGE>\n[Message] content=\x1b[31m{}\n</SYSTEM_MESSAGE>", "x".repeat(250));
        let task = subagent_task(&long).unwrap();
        assert_eq!(task.chars().count(), steery_driver_common::wire::SUB_AGENT_TASK);
        assert!(task.ends_with('…'));
        assert!(!task.chars().any(char::is_control));

        let tmp = TempRoot::new("hold-race");
        let id = "lead-race-1";
        let store = Store::new(&tmp.dir);
        let dir = tmp.dir.clone();
        let probe = std::thread::spawn(move || {
            for _ in 0..200 {
                let _ = store.driven_running(id);
            }
        });
        for _ in 0..200 {
            let lock = hold(&dir, id).expect("blocking LOCK_SH must not fail on concurrent probe");
            drop(lock);
        }
        probe.join().unwrap();
    }
}
