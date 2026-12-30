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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;
use serde_json::Value;
use steery_driver_common::quiet::Stamp;
use steery_sdk::wire::harness::{
    Event, Events, Execution, Failure, List, Listed, Locate, Located, Read, Sample, Session,
    SubAgent, TurnState,
};
use steery_sdk::Error;

use super::events;

const DATABASE: &str = "conversation_summaries.db";
const HISTORY: &str = "history.jsonl";
const PRESENCE: &str = "presence";
const BRAIN: &str = "brain";
const TRANSCRIPT_SEGMENTS: &[&str] = &[".system_generated", "logs", "transcript_full.jsonl"];
const SUBAGENTS_SEGMENTS: &[&str] = &[".system_generated", "subagents"];
/// The folder of the conversations' step databases.
const STEPS: &str = "conversations";

/// The folder of the conversations that a turn this driver ran opened.
#[cfg(test)]
const DRIVEN: &str = "steery/driven";
const DRIVEN_SEGMENTS: &[&str] = &["steery", "driven"];
/// The folder of the liveness locks held by turns this driver is running.
const RUNNING_SEGMENTS: &[&str] = &["steery", "running"];
/// Maximum byte length of a valid Antigravity conversation identifier.
const MAX_ID_LEN: usize = 128;
/// How many opening transcript lines [`head`] scans past injected hook steps to find the
/// first prompt or sub-agent task.
const HEAD_LINES: usize = 32;

/// How far after a typed prompt its new conversation's first step may come. The terminal
/// writes the prompt to its history before it opens the conversation: 0.7 s before, as
/// recorded.
const FIRST_STEP: u64 = 30_000;

/// How deep sub-agents that start sub-agents are followed.
pub(super) const DEPTH: usize = 4;

/// Antigravity writes Go's zero time (`0001-01-01 00:00:00+00:00`) for empty, zero-step
/// placeholder rows that never produce a transcript. Filtering `last_modified_time >= EPOCH`
/// lets SQLite use `idx_conversation_summaries_last_modified_time` and skip tens of thousands
/// of ghost rows.
const EPOCH: &str = "1970-01-01";

/// How recent a conversation must be to be checked as an unlisted candidate lead for a
/// brand-new sub-agent hook before `conversation_summaries.db` records its parent.
const RECENT_LEAD_MS: u64 = 15 * 60 * 1000;

const COLUMNS: &str = "conversation_id, title, last_modified_time, workspace_uris, \
     parent_conversation_id, agent_name";

/// Antigravity's conversations under its root, with stamp-validated caches for the SQLite
/// summary index, transcript heads, sub-agent spawn scans, and idle turn samples.
#[derive(Clone)]
pub struct Store {
    inner: Arc<StoreInner>,
}

struct StoreInner {
    root: PathBuf,
    workspaces: Option<PathBuf>,
    indexes: Mutex<HashMap<PathBuf, CachedIndex>>,
    roots: Mutex<HashMap<String, PathBuf>>,
    heads: Mutex<HashMap<PathBuf, KeptHead>>,
    started: Mutex<HashMap<String, KeptStarted>>,
    idle: Mutex<HashMap<String, KeptIdle>>,
}

/// A validated single-segment Antigravity conversation identifier.
///
/// Rejects empty strings, leading dots or dashes, path separators, traversal segments,
/// control characters, and overly long inputs so callers cannot escape a store root or
/// inject CLI flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ConversationId<'a>(&'a str);

impl<'a> ConversationId<'a> {
    pub(super) fn parse(id: &'a str) -> Option<Self> {
        let bytes = id.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_ID_LEN {
            return None;
        }
        if !bytes[0].is_ascii_alphanumeric() {
            return None;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        Some(Self(id))
    }

    pub(super) fn as_str(self) -> &'a str {
        self.0
    }
}

pub(super) fn safe_conversation_id(id: &str) -> Option<&str> {
    ConversationId::parse(id).map(ConversationId::as_str)
}

#[derive(Clone, Copy)]
enum LeafKind {
    File,
    Dir,
}

fn is_single_normal_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('/')
        && !seg.contains('\\')
        && !seg.contains('\0')
}

/// Build `root/<segments...>` ensuring every segment is a single normal path component and
/// no existing component strictly below `root` is a symlink or has an unexpected file type.
/// When `must_exist` is true, every component must exist and the canonical leaf must stay
/// inside `canonical_or_self(root)`.
fn confined_path(
    root: &Path,
    segments: &[&str],
    leaf: LeafKind,
    must_exist: bool,
) -> Option<PathBuf> {
    let base = canonical_or_self(root);
    if must_exist && !std::fs::metadata(&base).ok()?.is_dir() {
        return None;
    }
    let last = segments.len().checked_sub(1)?;
    let mut cur = base.clone();
    let mut missing = false;
    for (i, seg) in segments.iter().enumerate() {
        if !is_single_normal_segment(seg) {
            return None;
        }
        cur.push(seg);
        if missing {
            continue;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    return None;
                }
                if i < last {
                    if !ft.is_dir() {
                        return None;
                    }
                } else {
                    match leaf {
                        LeafKind::File if !ft.is_file() => return None,
                        LeafKind::Dir if !ft.is_dir() => return None,
                        _ => {}
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if must_exist {
                    return None;
                }
                missing = true;
            }
            Err(_) => return None,
        }
    }
    if must_exist {
        let canon = cur.canonicalize().ok()?;
        if !canon.starts_with(&base) {
            return None;
        }
        return Some(canon);
    }
    Some(cur)
}

fn confined_existing_file(root: &Path, segments: &[&str]) -> Option<PathBuf> {
    confined_path(root, segments, LeafKind::File, true)
}

fn confined_existing_dir(root: &Path, segments: &[&str]) -> Option<PathBuf> {
    confined_path(root, segments, LeafKind::Dir, true)
}

/// Whether `path` exists as a regular non-symlink file.
pub(super) fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn stamp_regular(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_file().then(|| Stamp::of(&meta))?
}

fn stamp_dir_non_symlink(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_dir().then(|| Stamp::of(&meta))?
}

/// Open `path` read-only without following a final symlink, verifying it is a regular file.
pub(super) fn open_regular_ro(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    {
        if !is_regular_non_symlink(path) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing non-regular or symlink file {}", path.display()),
            ));
        }
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing non-regular file {}", path.display()),
        ));
    }
    Ok(file)
}

fn ensure_confined_dir(root: &Path, segments: &[&str]) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let base = canonical_or_self(root);
    let mut cur = base.clone();
    for seg in segments {
        if !is_single_normal_segment(seg) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid Antigravity directory segment `{seg}`"),
            ));
        }
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if !meta.file_type().is_dir() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("refusing symlink or non-directory {}", cur.display()),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                        if !std::fs::symlink_metadata(&cur)?.file_type().is_dir() {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("refusing symlink or non-directory {}", cur.display()),
                            ));
                        }
                    }
                    Err(create_err) => return Err(create_err),
                }
            }
            Err(err) => return Err(err),
        }
    }
    let canon = cur.canonicalize()?;
    if !canon.starts_with(&base) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("confined directory escaped root: {}", canon.display()),
        ));
    }
    Ok(canon)
}

fn open_confined_write(dir: &Path, filename: &str) -> std::io::Result<File> {
    if !is_single_normal_segment(filename) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Antigravity filename `{filename}`"),
        ));
    }
    let target = dir.join(filename);
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && !meta.file_type().is_file()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing symlink or non-regular file {}", target.display()),
            ));
        }
    }
    let file = opts.open(&target)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing non-regular file {}", target.display()),
        ));
    }
    Ok(file)
}

/// A SQLite database and its WAL file as they stood when read: file metadata plus the
/// SQLite file-change counter (bytes 24..28 of the main database) and WAL header salt
/// (bytes 16..24 of `-wal`), so even same-millisecond in-place page writes invalidate it.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct DbStamp {
    db: Option<Stamp>,
    change_counter: Option<[u8; 4]>,
    wal: Option<Stamp>,
    wal_salt: Option<[u8; 8]>,
    shm_mx_frame: Option<[u8; 4]>,
}

impl DbStamp {
    pub(super) fn at(db_path: &Path) -> Self {
        let db = stamp_regular(db_path);
        let change_counter = db.and_then(|_| read_bytes_at::<4>(db_path, 24));
        let wal_path = suffix_path(db_path, "-wal");
        // An empty `-wal` carries no frames; SQLite may create or delete it on read-only open/close.
        let wal = stamp_regular(&wal_path).filter(|stamp| stamp.length() > 0);
        let wal_salt = wal.and_then(|_| read_bytes_at::<8>(&wal_path, 16));
        let shm_path = suffix_path(db_path, "-shm");
        let shm_mx_frame = wal.and_then(|_| {
            stamp_regular(&shm_path)?;
            read_bytes_at::<4>(&shm_path, 16)
        });
        Self {
            db,
            change_counter,
            wal,
            wal_salt,
            shm_mx_frame,
        }
    }
}

fn suffix_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(db_path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn read_bytes_at<const N: usize>(path: &Path, offset: u64) -> Option<[u8; N]> {
    let mut file = open_regular_ro(path).ok()?;
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = [0u8; N];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

struct CachedIndex {
    db_stamp: DbStamp,
    driven_stamp: Option<Stamp>,
    history_stamp: Option<Stamp>,
    has_firsts: bool,
    index: Arc<Index>,
}

struct KeptHead {
    stamp: Stamp,
    settled: bool,
    head: Head,
}

struct KeptStarted {
    stamp: Stamp,
    cursor: String,
    map: BTreeMap<String, (u64, String)>,
}

#[derive(Clone, Default)]
struct IdleAcc {
    model: Option<String>,
    began: Option<u64>,
    ended: Option<(u64, TurnState, Option<Failure>)>,
}

impl IdleAcc {
    fn fold(&mut self, events: &[Event]) {
        for event in events {
            match event {
                Event::Model { model: named, .. } => self.model = Some(named.clone()),
                Event::TurnBegan { at, .. } => self.began = Some(*at),
                Event::TurnEnded {
                    at, state, failure, ..
                } => self.ended = Some((*at, *state, failure.clone())),
                _ => {}
            }
        }
    }

    fn to_sample(&self, now: u64) -> Option<Sample> {
        let (at, state, failure) = self.ended.as_ref()?;
        let (state, error) = match state {
            TurnState::Failed => (
                Execution::Failed,
                failure.as_ref().map(|failure| failure.line.clone()),
            ),
            TurnState::Interrupted => (Execution::Interrupted, None),
            _ => (Execution::Finished, None),
        };
        Some(Sample {
            state,
            observed_at: now,
            started_at: self.began,
            ended_at: Some(*at),
            model: self.model.clone(),
            thinking: None,
            error,
            account: None,
            vendor_model: None,
            vacant: true,
            if_unheld: true,
        })
    }
}

struct KeptIdle {
    transcript_stamp: Stamp,
    steps_stamp: DbStamp,
    cursor: String,
    base: IdleAcc,
    settled: IdleAcc,
}

/// One row of the database.
#[derive(Clone, PartialEq, Eq)]
struct Row {
    id: String,
    title: String,
    raw_modified: String,
    modified: Option<u64>,
    cwd: Option<PathBuf>,
    parent: String,
    agent: String,
}

struct LoadedRows {
    rows: BTreeMap<String, Row>,
    children: HashMap<String, Vec<String>>,
    max_raw_modified: Option<String>,
}

/// What was read of the root at one call.
struct Index {
    rows: BTreeMap<String, Row>,
    children: HashMap<String, Vec<String>>,
    /// The conversations a person typed into.
    typed: HashSet<String>,
    complete: bool,
    max_raw_modified: Option<String>,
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
#[derive(Clone, Default)]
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

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn upsert_row(
    rows: &mut BTreeMap<String, Row>,
    children: &mut HashMap<String, Vec<String>>,
    max_raw_modified: &mut Option<String>,
    mut row: Row,
) {
    if ConversationId::parse(&row.id).is_none() {
        return;
    }
    if !row.parent.is_empty() && ConversationId::parse(&row.parent).is_none() {
        row.parent.clear();
    }
    if !row.raw_modified.is_empty()
        && max_raw_modified
            .as_deref()
            .is_none_or(|max| row.raw_modified.as_str() > max)
    {
        *max_raw_modified = Some(row.raw_modified.clone());
    }
    if let Some(old) = rows.get(&row.id)
        && old.parent != row.parent
        && !old.parent.is_empty()
        && let Some(list) = children.get_mut(&old.parent)
    {
        list.retain(|id| id != &row.id);
        if list.is_empty() {
            children.remove(&old.parent);
        }
    }
    if !row.parent.is_empty() {
        let list = children.entry(row.parent.clone()).or_default();
        if !list.iter().any(|id| id == &row.id) {
            list.push(row.id.clone());
        }
    }
    rows.insert(row.id.clone(), row);
}

impl Store {
    pub fn new(root: &Path) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                root: root.to_owned(),
                workspaces: None,
                indexes: Mutex::new(HashMap::new()),
                roots: Mutex::new(HashMap::new()),
                heads: Mutex::new(HashMap::new()),
                started: Mutex::new(HashMap::new()),
                idle: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Include per-workspace managed session-state directories under `<config>/session-state`.
    pub fn with_workspaces(self, config: &Path) -> Self {
        Self {
            inner: Arc::new(StoreInner {
                root: self.inner.root.clone(),
                workspaces: Some(config.to_path_buf()),
                indexes: Mutex::new(HashMap::new()),
                roots: Mutex::new(HashMap::new()),
                heads: Mutex::new(HashMap::new()),
                started: Mutex::new(HashMap::new()),
                idle: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn root_for(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        Some(self.root_for_id(id))
    }

    fn root_for_id(&self, id: ConversationId<'_>) -> PathBuf {
        if let Some(root) = lock(&self.inner.roots).get(id.as_str()).cloned()
            && root.is_dir()
        {
            return root;
        }
        if self.inner.workspaces.is_none() {
            return canonical_or_self(&self.inner.root);
        }
        let _ = self.index();
        if let Some(root) = lock(&self.inner.roots).get(id.as_str()).cloned()
            && root.is_dir()
        {
            return root;
        }
        let (all_roots, _) = self.all_roots();
        if all_roots.len() > 1
            && let Some(found) = find_artifact_root(&all_roots, id)
        {
            lock(&self.inner.roots).insert(id.as_str().to_owned(), found.clone());
            return found;
        }
        canonical_or_self(&self.inner.root)
    }

    /// `sessions/list`.
    pub fn list(&self, list: List) -> Listed {
        let index = self.index();
        let mut sessions = Vec::new();
        let mut excluded = Vec::new();
        for row in index.rows.values().filter(|row| row.parent.is_empty()) {
            if index.typed.contains(&row.id) {
                let session = self.session(&index, row);
                if list
                    .seen_since
                    .is_none_or(|since| session.updated_at >= since)
                {
                    sessions.push(session);
                }
            } else if list
                .seen_since
                .is_none_or(|since| row.modified.is_some_and(|at| at >= since))
            {
                excluded.push(row.id.clone());
            }
        }
        if index.complete {
            lock(&self.inner.started).retain(|id, _| index.rows.contains_key(id));
            lock(&self.inner.idle).retain(|id, _| index.rows.contains_key(id));
            lock(&self.inner.heads).retain(|path, _| {
                path.ancestors()
                    .find_map(|ancestor| {
                        let parent = ancestor.parent()?;
                        (parent.file_name().and_then(|n| n.to_str()) == Some(BRAIN))
                            .then(|| ancestor.file_name()?.to_str())
                            .flatten()
                    })
                    .is_some_and(|id| index.rows.contains_key(id))
            });
        }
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
        let transcript = self.transcript(id).ok_or_else(|| not_found(id))?;
        let steps = self.existing_steps(id);
        events::read(
            &transcript,
            steps.as_deref(),
            read.cursor.as_deref(),
            read.tail,
            settle,
        )
    }

    fn transcript_path(&self, id: ConversationId<'_>, must_exist: bool) -> Option<PathBuf> {
        let root = self.root_for_id(id);
        confined_path(
            &root,
            &[
                BRAIN,
                id.as_str(),
                TRANSCRIPT_SEGMENTS[0],
                TRANSCRIPT_SEGMENTS[1],
                TRANSCRIPT_SEGMENTS[2],
            ],
            LeafKind::File,
            must_exist,
        )
    }

    fn steps_path(&self, id: ConversationId<'_>, must_exist: bool) -> Option<PathBuf> {
        let root = self.root_for_id(id);
        let file = format!("{}.db", id.as_str());
        confined_path(&root, &[STEPS, &file], LeafKind::File, must_exist)
    }

    fn lock_path(&self, id: ConversationId<'_>, must_exist: bool) -> Option<PathBuf> {
        let root = self.root_for_id(id);
        let file = format!("{}.lock", id.as_str());
        confined_path(&root, &[PRESENCE, &file], LeafKind::File, must_exist)
    }

    fn driven_lock_path(&self, id: ConversationId<'_>, must_exist: bool) -> Option<PathBuf> {
        let root = self.root_for_id(id);
        let file = format!("{}.lock", id.as_str());
        confined_path(
            &root,
            &[RUNNING_SEGMENTS[0], RUNNING_SEGMENTS[1], &file],
            LeafKind::File,
            must_exist,
        )
    }

    pub(super) fn transcript(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.transcript_path(id, false)
    }

    pub(super) fn existing_transcript(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.transcript_path(id, true)
    }

    /// The step database of the conversation `id`.
    #[cfg(test)]
    pub(super) fn steps(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.steps_path(id, false)
    }

    /// An existing non-symlink step database of the conversation `id`.
    pub(super) fn existing_steps(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.steps_path(id, true)
    }

    /// Why the newest turn of the conversation `id` failed, as its transcript's newest steps
    /// and its step database say; none where it did not fail. The turn is read as ended.
    pub(super) fn failure(&self, id: &str) -> Option<Failure> {
        let transcript = self.existing_transcript(id)?;
        let steps = self.existing_steps(id);
        let read = events::read(
            &transcript,
            steps.as_deref(),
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

    /// An existing non-symlink presence lock of the conversation `id`.
    pub(super) fn existing_lock(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.lock_path(id, true)
    }

    /// The liveness lock of the conversation `id`, which a turn this driver runs holds.
    #[cfg(test)]
    pub(super) fn driven_lock(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.driven_lock_path(id, false)
    }

    /// An existing non-symlink liveness lock of the conversation `id`.
    pub(super) fn existing_driven_lock(&self, id: &str) -> Option<PathBuf> {
        let id = ConversationId::parse(id)?;
        self.driven_lock_path(id, true)
    }

    /// The held presence lock of conversation `id`, when an interactive Antigravity window
    /// holds an exclusive `flock` on it.
    pub(super) fn held_presence_lock(&self, id: &str) -> Option<PathBuf> {
        let path = self.existing_lock(id)?;
        let file = open_regular_ro(&path).ok()?;
        held(&file).then_some(path)
    }

    /// The held driven lock of conversation `id`, when a turn this driver runs holds a shared
    /// `flock` on it.
    pub(super) fn held_driven_lock(&self, id: &str) -> Option<PathBuf> {
        let path = self.existing_driven_lock(id)?;
        let file = open_regular_ro(&path).ok()?;
        held_shared(&file).then_some(path)
    }

    /// Whether an interactive Antigravity window holds `presence/<id>.lock`.
    pub(super) fn presence_running(&self, id: &str) -> bool {
        self.held_presence_lock(id).is_some()
    }

    /// Whether a turn this driver runs holds `steery/running/<id>.lock`.
    pub(super) fn driven_running(&self, id: &str) -> bool {
        self.held_driven_lock(id).is_some()
    }

    /// Whether Antigravity runs the conversation `id`, interactively or through a driven turn.
    pub(super) fn running(&self, id: &str) -> bool {
        self.presence_running(id) || self.driven_running(id)
    }

    /// Newest transcript modification time across `id` and all of its descendants.
    fn activity(&self, index: &Index, id: &str) -> Option<SystemTime> {
        std::iter::once(self.existing_transcript(id))
            .chain(
                index
                    .descendants(id)
                    .into_iter()
                    .map(|row| self.existing_transcript(&row.id)),
            )
            .flatten()
            .filter_map(|path| std::fs::symlink_metadata(path).ok()?.modified().ok())
            .max()
    }

    /// Whether any descendant of `id` wrote to its transcript within [`events::SETTLE`].
    fn has_active_descendant(&self, index: &Index, id: &str) -> bool {
        let now = SystemTime::now();
        index.descendants(id).into_iter().any(|row| {
            self.existing_transcript(&row.id)
                .and_then(|path| std::fs::symlink_metadata(path).ok())
                .and_then(|meta| meta.modified().ok())
                .and_then(|at| now.duration_since(at).ok())
                .is_some_and(|age| age < events::SETTLE)
        })
    }

    /// Role, type name, and state recorded in `brain/<lead>/.system_generated/subagents/<child>.json`.
    fn subagent_meta(&self, lead_id: &str, child_id: &str) -> SubAgentMeta {
        let (Some(lead_id), Some(child_id)) =
            (ConversationId::parse(lead_id), ConversationId::parse(child_id))
        else {
            return SubAgentMeta::default();
        };
        let root = self.root_for_id(lead_id);
        let file_name = format!("{}.json", child_id.as_str());
        let Some(path) = confined_existing_file(
            &root,
            &[
                BRAIN,
                lead_id.as_str(),
                SUBAGENTS_SEGMENTS[0],
                SUBAGENTS_SEGMENTS[1],
                &file_name,
            ],
        ) else {
            return SubAgentMeta::default();
        };
        let Ok(mut file) = open_regular_ro(&path) else {
            return SubAgentMeta::default();
        };
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return SubAgentMeta::default();
        }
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
    ///
    /// Reuses (and incrementally refreshes once per DB/WAL change) the cached index rather
    /// than opening a fresh SQLite connection on every `terminal` call.
    pub(super) fn folder(&self, id: &str) -> Result<Option<PathBuf>, Error> {
        let Some(id) = ConversationId::parse(id) else {
            return Ok(None);
        };
        let index = self.try_index().map_err(|error| {
            steery_driver_common::outcome::unclassified(format!("cannot read Antigravity's {DATABASE}: {error}"))
        })?;
        Ok(index.rows.get(id.as_str()).and_then(|row| row.cwd.clone()))
    }

    /// The conversation at the top of the sub-agent `id` runs under, where it is one:
    /// follows `parent_conversation_id` in the cached index first, then falls back to
    /// `brain/<lead>/.system_generated/subagents/<child>.json` for a sub-agent whose first
    /// hook fires before the database records its parent.
    pub(super) fn lead(&self, id: &str) -> Option<String> {
        let id = ConversationId::parse(id)?;
        let index = self.index();
        let mut found = None;
        let mut child = id.as_str().to_owned();
        let mut steps = 0;
        while steps < DEPTH {
            let Some(parent) = index
                .rows
                .get(&child)
                .map(|row| row.parent.as_str())
                .and_then(safe_conversation_id)
            else {
                break;
            };
            child = parent.to_owned();
            found = Some(child.clone());
            steps += 1;
        }
        if steps >= DEPTH {
            return found;
        }
        let candidates: Vec<(PathBuf, String)> = if index.rows.is_empty() {
            let (all_roots, _) = self.all_roots();
            let mut out = Vec::new();
            for root in all_roots {
                let Some(brain_dir) = confined_existing_dir(&root, &[BRAIN]) else {
                    continue;
                };
                let Ok(entries) = std::fs::read_dir(brain_dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    if let Ok(name) = entry.file_name().into_string()
                        && safe_conversation_id(&name).is_some()
                    {
                        out.push((root.clone(), name));
                    }
                }
            }
            out
        } else {
            let cutoff = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| u64::try_from(d.as_millis()).ok())
                .unwrap_or_default()
                .saturating_sub(RECENT_LEAD_MS);
            let mut set: HashSet<&str> = HashSet::new();
            for id in &index.typed {
                if safe_conversation_id(id).is_some() {
                    set.insert(id.as_str());
                }
            }
            for id in index.children.keys() {
                if safe_conversation_id(id).is_some() {
                    set.insert(id.as_str());
                }
            }
            for row in index.rows.values() {
                if (row.modified.is_some_and(|at| at >= cutoff) || index.rows.len() <= 256)
                    && safe_conversation_id(&row.id).is_some()
                {
                    set.insert(row.id.as_str());
                }
            }
            set.into_iter()
                .filter_map(|lead| Some((self.root_for(lead)?, lead.to_owned())))
                .collect()
        };
        for _ in steps..DEPTH {
            let file = format!("{child}.json");
            let Some((_, lead)) = candidates.iter().find(|(root, lead)| {
                confined_existing_file(
                    root,
                    &[
                        BRAIN,
                        lead,
                        SUBAGENTS_SEGMENTS[0],
                        SUBAGENTS_SEGMENTS[1],
                        &file,
                    ],
                )
                .is_some()
            }) else {
                break;
            };
            child = lead.clone();
            found = Some(lead.clone());
        }
        found
    }

    /// How the conversation's last turn ended, read incrementally from the last cursor and
    /// cached while both the transcript and its step database stand unchanged.
    pub(super) fn idle(&self, id: &str, now: u64) -> Option<Sample> {
        let id = ConversationId::parse(id)?.as_str();
        let Some(path) = self.existing_transcript(id) else {
            lock(&self.inner.idle).remove(id);
            return None;
        };
        let Some(transcript_stamp) = stamp_regular(&path) else {
            lock(&self.inner.idle).remove(id);
            return None;
        };
        let steps = self.existing_steps(id);
        let steps_stamp = steps.as_deref().map(DbStamp::at).unwrap_or_default();
        let kept = {
            let map = lock(&self.inner.idle);
            if let Some(kept) = map.get(id) {
                if kept.transcript_stamp == transcript_stamp && kept.steps_stamp == steps_stamp {
                    return kept.settled.to_sample(now);
                }
                Some((kept.cursor.clone(), kept.base.clone()))
            } else {
                None
            }
        };
        let (mut cursor, mut base) = match kept {
            Some((cursor, base)) => (Some(cursor), base),
            None => (None, IdleAcc::default()),
        };
        loop {
            let batch = events::read(
                &path,
                steps.as_deref(),
                cursor.as_deref(),
                None,
                events::Settle::Hold,
            )
            .ok()?;
            if batch.reset {
                base = IdleAcc::default();
            }
            base.fold(&batch.events);
            let done = !batch.more || cursor.as_deref() == Some(batch.cursor.as_str());
            cursor = Some(batch.cursor);
            if done {
                break;
            }
        }
        let cursor = cursor?;
        let mut settled = base.clone();
        let end = events::read(
            &path,
            steps.as_deref(),
            Some(&cursor),
            None,
            events::Settle::Ended,
        )
        .ok()?;
        if end.reset {
            settled = IdleAcc::default();
        }
        settled.fold(&end.events);
        let sample = settled.to_sample(now);
        lock(&self.inner.idle).insert(
            id.to_owned(),
            KeptIdle {
                transcript_stamp,
                steps_stamp,
                cursor,
                base,
                settled,
            },
        );
        sample
    }

    fn session(&self, index: &Index, row: &Row) -> Session {
        let transcript = self.transcript(&row.id);
        let head = transcript
            .as_deref()
            .map(|path| self.head(path))
            .unwrap_or_default();
        let updated_at = [
            row.modified,
            transcript.as_deref().and_then(events::changed),
            head.started,
        ]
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
            transcripts: transcript.into_iter().collect(),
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
                    .children_of(&lead_row.id)
                    .iter()
                    .filter_map(|id| index.rows.get(id))
                    .collect();
                if children.is_empty() {
                    continue;
                }
                let started = self.started(&lead_row.id);
                for child in children {
                    let transcript = self.transcript(&child.id);
                    let head = transcript
                        .as_deref()
                        .map(|path| self.head(path))
                        .unwrap_or_default();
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
                        transcripts: transcript.into_iter().collect(),
                    });
                    next.push((Some(child.id.clone()), child));
                }
            }
            leads = next;
        }
        found
    }

    /// The sub-agents that a conversation's calls started: when, and by which call.
    /// Paginates across batches and resumes from its last cursor while the transcript grows,
    /// returning immediately without reading the file when unchanged.
    fn started(&self, id: &str) -> BTreeMap<String, (u64, String)> {
        let Some(id) = safe_conversation_id(id) else {
            return BTreeMap::new();
        };
        let Some(path) = self.existing_transcript(id) else {
            lock(&self.inner.started).remove(id);
            return BTreeMap::new();
        };
        let Some(stamp) = stamp_regular(&path) else {
            lock(&self.inner.started).remove(id);
            return BTreeMap::new();
        };
        let kept = {
            let map = lock(&self.inner.started);
            if let Some(kept) = map.get(id) {
                if kept.stamp == stamp {
                    return kept.map.clone();
                }
                Some((kept.cursor.clone(), kept.map.clone()))
            } else {
                None
            }
        };
        let (mut cursor, mut out) = match kept {
            Some((cursor, out)) => (Some(cursor), out),
            None => (None, BTreeMap::new()),
        };
        loop {
            let Ok(batch) =
                events::read(&path, None, cursor.as_deref(), None, events::Settle::Hold)
            else {
                return out;
            };
            if batch.reset {
                out.clear();
            }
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
            let done = !batch.more || cursor.as_deref() == Some(batch.cursor.as_str());
            cursor = Some(batch.cursor);
            if done {
                break;
            }
        }
        if let Some(cursor) = cursor {
            lock(&self.inner.started).insert(
                id.to_owned(),
                KeptStarted {
                    stamp,
                    cursor,
                    map: out.clone(),
                },
            );
        }
        out
    }

    /// Cached opening steps of a transcript: once its head has settled (`USER_INPUT`,
    /// sub-agent task, model response, or `HEAD_LINES` scanned), an append-only file never
    /// invalidates it.
    fn head(&self, transcript: &Path) -> Head {
        let Some(stamp) = stamp_regular(transcript) else {
            lock(&self.inner.heads).remove(transcript);
            return Head::default();
        };
        if let Some(kept) = lock(&self.inner.heads).get(transcript)
            && (kept.stamp == stamp
                || (kept.settled
                    && kept.stamp.file() == stamp.file()
                    && stamp.length() >= kept.stamp.length()))
        {
            return kept.head.clone();
        }
        let (parsed, settled) = head(transcript);
        lock(&self.inner.heads).insert(
            transcript.to_owned(),
            KeptHead {
                stamp,
                settled,
                head: parsed.clone(),
            },
        );
        parsed
    }

    fn index(&self) -> Arc<Index> {
        self.try_index().unwrap_or_else(|_| {
            Arc::new(Index {
                rows: BTreeMap::new(),
                children: HashMap::new(),
                typed: HashSet::new(),
                complete: false,
                max_raw_modified: None,
            })
        })
    }

    fn all_roots(&self) -> (Vec<PathBuf>, bool) {
        let host = canonical_or_self(&self.inner.root);
        let mut all_roots = vec![host];
        let mut ws_complete = true;
        if let Some(config) = &self.inner.workspaces {
            let (ws_roots, whole) = steery_driver_common::isolation::workspace_state_dirs(
                config,
                ".gemini/antigravity-cli",
            );
            ws_complete = whole;
            for ws_root in ws_roots {
                if !all_roots.contains(&ws_root) {
                    all_roots.push(ws_root);
                }
            }
        }
        (all_roots, ws_complete)
    }

    fn try_index(&self) -> rusqlite::Result<Arc<Index>> {
        let (all_roots, ws_complete) = self.all_roots();
        if ws_complete {
            lock(&self.inner.indexes).retain(|root, _| all_roots.contains(root));
        }
        if all_roots.len() == 1 && ws_complete {
            let single = self.try_index_root(&all_roots[0])?;
            lock(&self.inner.roots).clear();
            return Ok(single);
        }
        let mut rows: BTreeMap<String, Row> = BTreeMap::new();
        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        let mut typed = HashSet::new();
        let mut complete = ws_complete;
        let mut max_raw_modified: Option<String> = None;
        let mut id_roots = HashMap::new();
        for (idx, root) in all_roots.iter().enumerate() {
            match self.try_index_root(root) {
                Ok(part) => {
                    complete &= part.complete;
                    for (id, row) in &part.rows {
                        if rows
                            .get(id)
                            .is_some_and(|existing| !row_is_newer(row, existing))
                        {
                            continue;
                        }
                        id_roots.insert(id.clone(), root.clone());
                        upsert_row(&mut rows, &mut children, &mut max_raw_modified, row.clone());
                    }
                    typed.extend(part.typed.iter().cloned());
                }
                Err(_) if idx > 0 => {
                    complete = false;
                }
                Err(err) => return Err(err),
            }
        }
        *lock(&self.inner.roots) = id_roots;
        Ok(Arc::new(Index {
            rows,
            children,
            typed,
            complete,
            max_raw_modified,
        }))
    }

    fn try_index_root(&self, root: &Path) -> rusqlite::Result<Arc<Index>> {
        let db_path = root.join(DATABASE);
        let db_stamp = DbStamp::at(&db_path);
        let driven_stamp = confined_existing_dir(root, DRIVEN_SEGMENTS)
            .as_deref()
            .and_then(stamp_dir_non_symlink);
        let history_stamp = confined_existing_file(root, &[HISTORY])
            .as_deref()
            .and_then(stamp_regular);
        let mut guard = lock(&self.inner.indexes);
        if let Some(cached) = guard.get(root)
            && cached.db_stamp == db_stamp
            && cached.driven_stamp == driven_stamp
            && cached.history_stamp == history_stamp
        {
            return Ok(Arc::clone(&cached.index));
        }
        let (rows, children, max_raw_modified, complete) = if let Some(cached) = guard.get(root)
            && cached.db_stamp == db_stamp
            && cached.index.complete
        {
            (
                cached.index.rows.clone(),
                cached.index.children.clone(),
                cached.index.max_raw_modified.clone(),
                true,
            )
        } else {
            match self.load_rows(&db_path, guard.get(root).map(|c| c.index.as_ref()))? {
                Some(loaded) => (loaded.rows, loaded.children, loaded.max_raw_modified, true),
                None => {
                    if let Some(cached) = guard.get_mut(root)
                        && cached.driven_stamp == driven_stamp
                        && cached.history_stamp == history_stamp
                    {
                        cached.db_stamp = db_stamp;
                        return Ok(Arc::clone(&cached.index));
                    }
                    let Some(prev) = guard.get(root) else {
                        unreachable!("load_rows returns None only when a previous index exists");
                    };
                    (
                        prev.index.rows.clone(),
                        prev.index.children.clone(),
                        prev.index.max_raw_modified.clone(),
                        true,
                    )
                }
            }
        };
        let (typed, has_firsts) = if let Some(cached) = guard.get(root)
            && !cached.has_firsts
            && cached.driven_stamp == driven_stamp
            && cached.history_stamp == history_stamp
        {
            (cached.index.typed.clone(), false)
        } else {
            self.typed_in(root, &rows)
        };
        let index = Arc::new(Index {
            rows,
            children,
            typed,
            complete,
            max_raw_modified,
        });
        guard.insert(
            root.to_path_buf(),
            CachedIndex {
                db_stamp,
                driven_stamp,
                history_stamp,
                has_firsts,
                index: Arc::clone(&index),
            },
        );
        Ok(index)
    }

    /// Load rows from `conversation_summaries.db`, using an indexed delta query on
    /// `last_modified_time` when a previous complete index is available and falling back to
    /// a full scan if any row was deleted or inserted with an older timestamp. Returns
    /// `Ok(None)` when `prev` is already identical to the database so callers avoid cloning.
    fn load_rows(&self, path: &Path, prev: Option<&Index>) -> rusqlite::Result<Option<LoadedRows>> {
        match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Some(LoadedRows {
                    rows: BTreeMap::new(),
                    children: HashMap::new(),
                    max_raw_modified: None,
                }));
            }
            Ok(meta) if meta.file_type().is_file() => {}
            _ => return Err(rusqlite::Error::InvalidPath(path.to_path_buf())),
        }
        let db = open_ro(path)?;
        if let Some(prev) = prev
            && prev.complete
            && let Some(since) = prev.max_raw_modified.as_deref()
        {
            let db_count: usize = db
                .query_row(
                    "select count(*) from conversation_summaries where last_modified_time >= ?1",
                    [EPOCH],
                    |row| row.get::<_, i64>(0),
                )?
                .try_into()
                .unwrap_or(usize::MAX);
            if db_count >= prev.rows.len() {
                let window = delta_since(since);
                let delta = read_rows_since(&db, &window)?;
                if db_count == prev.rows.len()
                    && delta.iter().all(|row| prev.rows.get(&row.id) == Some(row))
                {
                    return Ok(None);
                }
                let mut rows = prev.rows.clone();
                let mut children = prev.children.clone();
                let mut max_raw_modified = prev.max_raw_modified.clone();
                for row in delta {
                    upsert_row(&mut rows, &mut children, &mut max_raw_modified, row);
                }
                if rows.len() == db_count {
                    return Ok(Some(LoadedRows {
                        rows,
                        children,
                        max_raw_modified,
                    }));
                }
            }
        }
        let all = read_rows_since(&db, EPOCH)?;
        let mut rows = BTreeMap::new();
        let mut children = HashMap::new();
        let mut max_raw_modified = None;
        for row in all {
            upsert_row(&mut rows, &mut children, &mut max_raw_modified, row);
        }
        Ok(Some(LoadedRows {
            rows,
            children,
            max_raw_modified,
        }))
    }

    /// The conversations that `history.jsonl` says a person typed into, and those a turn
    /// this driver ran opened. Returns `(typed, has_firsts)`.
    fn typed_in(&self, root: &Path, rows: &BTreeMap<String, Row>) -> (HashSet<String>, bool) {
        let mut typed: HashSet<String> = confined_existing_dir(root, DRIVEN_SEGMENTS)
            .and_then(|dir| std::fs::read_dir(dir).ok())
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|id| safe_conversation_id(id).is_some())
            .collect();
        let Some(file) = confined_existing_file(root, &[HISTORY])
            .and_then(|path| open_regular_ro(&path).ok())
        else {
            return (typed, false);
        };
        let mut firsts = Vec::new();
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(prompt) = serde_json::from_str::<Typed>(&line) else {
                continue;
            };
            match prompt.conversation {
                Some(id) if safe_conversation_id(&id).is_some() => {
                    typed.insert(id);
                }
                Some(_) => {}
                None => firsts.push(prompt),
            }
        }
        if firsts.is_empty() {
            return (typed, false);
        }
        let workspaces: HashSet<&Option<PathBuf>> =
            firsts.iter().map(|prompt| &prompt.workspace).collect();
        let min_from = firsts
            .iter()
            .map(|prompt| prompt.timestamp - prompt.timestamp % 1000)
            .min()
            .unwrap_or(0);
        let started: Vec<(&Row, u64)> = rows
            .values()
            .filter(|row| {
                row.parent.is_empty()
                    && workspaces.contains(&row.cwd)
                    && row.modified.is_none_or(|at| at >= min_from)
            })
            .filter_map(|row| {
                let transcript = confined_existing_file(
                    root,
                    &[
                        BRAIN,
                        &row.id,
                        TRANSCRIPT_SEGMENTS[0],
                        TRANSCRIPT_SEGMENTS[1],
                        TRANSCRIPT_SEGMENTS[2],
                    ],
                )?;
                Some((row, self.head(&transcript).started?))
            })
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
        (typed, true)
    }
}

fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn row_is_newer(incoming: &Row, existing: &Row) -> bool {
    match (incoming.modified, existing.modified) {
        (Some(a), Some(b)) if a != b => a > b,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        _ => incoming.raw_modified > existing.raw_modified,
    }
}

fn conversation_artifact_mtime(root: &Path, id: ConversationId<'_>) -> Option<SystemTime> {
    let db = format!("{}.db", id.as_str());
    let lock = format!("{}.lock", id.as_str());
    let files = [
        confined_existing_file(
            root,
            &[
                BRAIN,
                id.as_str(),
                TRANSCRIPT_SEGMENTS[0],
                TRANSCRIPT_SEGMENTS[1],
                TRANSCRIPT_SEGMENTS[2],
            ],
        ),
        confined_existing_file(root, &[STEPS, &db]),
        confined_existing_file(root, &[PRESENCE, &lock]),
        confined_existing_file(root, &[RUNNING_SEGMENTS[0], RUNNING_SEGMENTS[1], &lock]),
    ];
    let mut newest: Option<SystemTime> = None;
    for path in files.into_iter().flatten() {
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.file_type().is_file()
        {
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            newest = Some(newest.map_or(mtime, |prev| prev.max(mtime)));
        }
    }
    if newest.is_some() {
        return newest;
    }
    let brain_dir = confined_existing_dir(root, &[BRAIN, id.as_str()])?;
    std::fs::symlink_metadata(&brain_dir)
        .ok()
        .filter(|meta| meta.file_type().is_dir())
        .map(|meta| meta.modified().unwrap_or(UNIX_EPOCH))
}

fn find_artifact_root(roots: &[PathBuf], id: ConversationId<'_>) -> Option<PathBuf> {
    roots
        .iter()
        .filter_map(|root| Some((conversation_artifact_mtime(root, id)?, root)))
        .max_by_key(|(mtime, _)| *mtime)
        .map(|(_, root)| root.clone())
}

fn open_ro(path: &Path) -> rusqlite::Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    Ok(db)
}

fn row_from_sqlite(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let text = |i| {
        row.get::<_, Option<String>>(i)
            .map(Option::unwrap_or_default)
    };
    let raw_modified = text(2)?;
    Ok(Row {
        id: text(0)?,
        title: text(1)?,
        modified: sqlite_millis(&raw_modified),
        raw_modified,
        cwd: serde_json::from_str::<Vec<String>>(&text(3)?)
            .ok()
            .and_then(|uris| uris.first().and_then(|uri| path_of(uri))),
        parent: text(4)?,
        agent: text(5)?,
    })
}

fn delta_since(max_raw_modified: &str) -> String {
    if let Ok(at) = chrono::DateTime::parse_from_str(max_raw_modified, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return (at.with_timezone(&chrono::Utc) - chrono::Duration::seconds(5))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
    }
    max_raw_modified.to_owned()
}

fn read_rows_since(db: &Connection, since: &str) -> rusqlite::Result<Vec<Row>> {
    let mut statement = db.prepare(&format!(
        "select {COLUMNS} from conversation_summaries where last_modified_time >= ?1"
    ))?;
    statement.query_map([since], row_from_sqlite)?.collect()
}

impl Index {
    /// A conversation a person typed into, by its id.
    fn listed(&self, id: &str) -> Result<&Row, Error> {
        self.rows
            .get(id)
            .filter(|row| row.parent.is_empty() && self.typed.contains(id))
            .ok_or_else(|| not_found(id))
    }

    fn children_of(&self, id: &str) -> &[String] {
        self.children.get(id).map_or(&[], Vec::as_slice)
    }

    /// The sub-agents' runs under a conversation, to [`DEPTH`].
    fn descendants(&self, id: &str) -> Vec<&Row> {
        let mut found = Vec::new();
        let mut leads: Vec<&str> = vec![id];
        for _ in 0..DEPTH {
            let mut next = Vec::new();
            for lead in leads {
                for child_id in self.children_of(lead) {
                    if let Some(row) = self.rows.get(child_id) {
                        next.push(row.id.as_str());
                        found.push(row);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            leads = next;
        }
        found
    }
}

/// What the opening steps of a transcript say: when it began, the person's first prompt, or
/// the message a lead sent its sub-agent (`... content=<task>` inside `<SYSTEM_MESSAGE>`).
/// Scans past any `SessionStart` (`SYSTEM_SDK`) steps that hooks inject at line 0.
/// Also returns whether the head is settled (will not change as further lines append).
fn head(transcript: &Path) -> (Head, bool) {
    let Ok(file) = open_regular_ro(transcript) else {
        return (Head::default(), false);
    };
    let mut head = Head::default();
    let mut seen = 0;
    let mut settled = false;
    for line in BufReader::new(file)
        .lines()
        .take(HEAD_LINES)
        .map_while(Result::ok)
    {
        seen += 1;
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
                settled = true;
                break;
            }
            Some("SYSTEM_MESSAGE") if step["source"].as_str() != Some("SYSTEM_SDK") => {
                if let Some(task) = subagent_task(content) {
                    head.task = Some(task);
                    settled = true;
                    break;
                }
            }
            Some("PLANNER_RESPONSE" | "GENERIC") => {
                settled = true;
                break;
            }
            _ => {}
        }
    }
    if seen >= HEAD_LINES {
        settled = true;
    }
    (head, settled)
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
    Error::refused(steery_sdk::refusal::Word::Gone, format!("Antigravity keeps no conversation `{id}` that a person typed into or drove here"))
}

/// Mark the conversation `id` as one a turn this driver ran opened ([`DRIVEN`]).
pub(super) fn drove(root: &Path, id: &str) -> std::io::Result<()> {
    let id = ConversationId::parse(id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Antigravity conversation id `{id}`"),
        )
    })?;
    let driven = ensure_confined_dir(root, DRIVEN_SEGMENTS)?;
    open_confined_write(&driven, id.as_str()).map(drop)
}

/// Hold a shared `flock` on `<root>/steery/running/<id>.lock` for the duration of a driven
/// turn so `sessions/read` knows the conversation and its sub-agents are live even though
/// `agy acp` creates no `<root>/presence/<id>.lock`. Dropping the returned `File` (or process
/// exit) releases the lock in the kernel.
pub(super) fn hold(root: &Path, id: &str) -> std::io::Result<File> {
    let id = ConversationId::parse(id).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid Antigravity conversation id `{id}`"),
        )
    })?;
    let dir = ensure_confined_dir(root, RUNNING_SEGMENTS)?;
    let file = open_confined_write(&dir, &format!("{}.lock", id.as_str()))?;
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

    const TRANSCRIPT: &str = ".system_generated/logs/transcript_full.jsonl";
    const SUBAGENTS: &str = ".system_generated/subagents";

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
        let long = format!(
            "<SYSTEM_MESSAGE>\n[Message] content=\x1b[31m{}\n</SYSTEM_MESSAGE>",
            "x".repeat(250)
        );
        let task = subagent_task(&long).unwrap();
        assert_eq!(
            task.chars().count(),
            steery_driver_common::wire::SUB_AGENT_TASK
        );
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

    #[test]
    fn index_cache_tracks_inserts_updates_deletes_wal_and_seen_since() {
        let tmp = TempRoot::new("index-cache");
        // Enable WAL mode like live Antigravity.
        {
            let db = Connection::open(tmp.dir.join(DATABASE)).unwrap();
            let _: String = db
                .query_row("pragma journal_mode = wal", [], |r| r.get(0))
                .unwrap();
            db.execute(
                "create index idx_mod on conversation_summaries(last_modified_time)",
                [],
            )
            .unwrap();
        }
        let insert = |id: &str, title: &str, modified: &str, parent: &str| {
            let db = Connection::open(tmp.dir.join(DATABASE)).unwrap();
            db.execute(
                "insert or replace into conversation_summaries values (?1, ?2, ?3, ?4, ?5, '')",
                rusqlite::params![id, title, modified, r#"["file:///tmp/w"]"#, parent],
            )
            .unwrap();
        };
        let t_old = "2026-11-01 00:00:00.000000+00:00";
        let t_new = "2026-12-05 10:00:00.000000+00:00";
        let t_newer = "2026-12-05 10:05:00.000000+00:00";

        drove(&tmp.dir, "lead-1").unwrap();
        insert("ghost-zero", "", "0001-01-01 00:00:00+00:00", "");
        insert("lead-1", "First title", t_new, "");
        insert("excl-old", "Old headless", t_old, "");
        insert("excl-new", "New headless", t_new, "");

        let store = Store::new(&tmp.dir);
        let idx1 = store.index();
        let idx2 = store.index();
        assert!(
            Arc::ptr_eq(&idx1, &idx2),
            "unchanged DB must reuse Arc<Index>"
        );

        // seen_since: None returns all excluded; seen_since: Some filters old excluded out.
        let all = store.list(List::default());
        assert_eq!(all.sessions.len(), 1);
        assert_eq!(all.sessions[0].title.as_deref(), Some("First title"));
        assert_eq!(all.excluded, vec!["excl-new", "excl-old"]);

        let since = sqlite_millis("2026-12-01 00:00:00.000000+00:00").unwrap();
        let recent = store.list(List {
            seen_since: Some(since),
            ..List::default()
        });
        assert_eq!(recent.sessions.len(), 1);
        assert_eq!(recent.excluded, vec!["excl-new"]);

        // WAL update in place -> folder() refreshes the cached index once, so index() reuses it.
        insert("lead-1", "Updated title", t_newer, "");
        assert_eq!(
            store.folder("lead-1").unwrap(),
            Some(PathBuf::from("/tmp/w"))
        );
        let idx_after_folder = store.index();
        assert_eq!(
            idx_after_folder.rows["lead-1"].title, "Updated title",
            "folder() must refresh the shared index on WAL changes"
        );
        assert!(
            Arc::ptr_eq(&idx_after_folder, &store.index()),
            "subsequent reads after folder() must hit the updated cache"
        );
        let after_update = store.list(List::default());
        assert_eq!(
            after_update.sessions[0].title.as_deref(),
            Some("Updated title")
        );

        // No-op WAL write (same row values) -> advances db_stamp without cloning Arc<Index>.
        insert("lead-1", "Updated title", t_newer, "");
        assert_eq!(
            store.folder("lead-1").unwrap(),
            Some(PathBuf::from("/tmp/w"))
        );
        assert!(
            Arc::ptr_eq(&idx_after_folder, &store.index()),
            "unchanged rows after WAL touch must reuse Arc<Index>"
        );

        // WAL insert of child -> children index updates incrementally.
        insert("child-1", "Sub", t_newer, "lead-1");
        let after_child = store.list(List::default());
        assert_eq!(after_child.sessions[0].sub_agents.len(), 1);
        assert_eq!(after_child.sessions[0].sub_agents[0].external_id, "child-1");
        assert_eq!(store.lead("child-1").as_deref(), Some("lead-1"));

        // WAL delete -> rows.len() != db_count falls back to full reload and drops row.
        {
            let db = Connection::open(tmp.dir.join(DATABASE)).unwrap();
            db.execute(
                "delete from conversation_summaries where conversation_id = 'excl-old'",
                [],
            )
            .unwrap();
        }
        let after_delete = store.list(List::default());
        assert_eq!(after_delete.excluded, vec!["excl-new"]);
    }

    #[test]
    fn idle_and_started_caches_tail_incrementally_and_handle_late_step_errors() {
        let tmp = TempRoot::new("idle-tail");
        let id = "conv-idle";
        drove(&tmp.dir, id).unwrap();
        tmp.add_row(id, "", "");
        tmp.write_transcript(
            id,
            &[
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-05T10:00:00Z","content":"<USER_REQUEST>one</USER_REQUEST>"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-05T10:00:05Z","tool_calls":[{"name":"invoke_subagent","args":{}}]}"#,
                r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-05T10:00:06Z","content":"{\"conversationId\":\"sub-1\"}"}"#,
                r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-05T10:00:10Z","content":"done one"}"#,
            ],
        );

        let store = Store::new(&tmp.dir);
        let s1 = store.idle(id, 1000).unwrap();
        assert_eq!(s1.state, Execution::Finished);
        // Repeat hit returns same settled state with updated observed_at.
        let s1_cached = store.idle(id, 2000).unwrap();
        assert_eq!(s1_cached.state, Execution::Finished);
        assert_eq!(s1_cached.observed_at, 2000);
        assert_eq!(store.started(id).keys().collect::<Vec<_>>(), vec!["sub-1"]);

        // Append a second prompt + second subagent call, left mid-turn (no answer yet).
        tmp.append_transcript(
            id,
            r#"{"step_index":4,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-05T10:01:00Z","content":"<USER_REQUEST>two</USER_REQUEST>"}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-05T10:01:02Z","tool_calls":[{"name":"invoke_subagent","args":{}}]}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":6,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-05T10:01:03Z","content":"{\"conversationId\":\"sub-2\"}"}"#,
        );
        let s2 = store.idle(id, 3000).unwrap();
        assert_eq!(s2.state, Execution::Interrupted);
        assert_eq!(
            store.started(id).keys().collect::<Vec<_>>(),
            vec!["sub-1", "sub-2"]
        );

        // A late ERROR_MESSAGE step 7 lands in conversations/<id>.db -> idle picks it up.
        let db_path = store.steps(id).unwrap();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let db = Connection::open(&db_path).unwrap();
        db.execute(
            "create table steps (idx integer primary key, step_type integer not null, step_payload blob)",
            [],
        )
        .unwrap();
        // Minimal valid ERROR_MESSAGE protobuf: field 24 -> field 3 -> field 1 = "rate limited", field 7 = 429.
        let err_msg = b"rate limited";
        let mut inner = vec![(1 << 3) | 2, err_msg.len() as u8];
        inner.extend_from_slice(err_msg);
        inner.extend_from_slice(&[7 << 3, 0xad, 0x03]); // varint 429
        let mut step24 = vec![(3 << 3) | 2, inner.len() as u8];
        step24.extend_from_slice(&inner);
        // Field 24 wire-type 2 = (24 << 3) | 2 = 194 -> 2-byte varint [0xc2, 0x01].
        let mut payload = vec![0xc2, 0x01, step24.len() as u8];
        payload.extend_from_slice(&step24);
        db.execute("insert into steps values (7, 17, ?1)", [&payload])
            .unwrap();
        drop(db);

        let s3 = store.idle(id, 4000).unwrap();
        assert_eq!(s3.state, Execution::Failed);
        assert_eq!(s3.error.as_deref(), Some("rate limited"));

        // Append a third turn that finishes cleanly -> idle advances past step 7.
        tmp.append_transcript(
            id,
            r#"{"step_index":8,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-05T10:02:00Z","content":"<USER_REQUEST>three</USER_REQUEST>"}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":9,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-05T10:02:05Z","content":"all good"}"#,
        );
        let s4 = store.idle(id, 5000).unwrap();
        assert_eq!(s4.state, Execution::Finished);
        assert!(s4.error.is_none());
    }

    #[test]
    fn planner_response_tokens_add_cache_reads_into_total_input() {
        let tmp = TempRoot::new("tokens-cache-split");
        let id = "tok-1";
        let path = tmp.write_transcript(
            id,
            &[
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-13T16:49:01Z","content":"<USER_REQUEST>hi</USER_REQUEST>"}"#,
                r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-13T16:49:05Z","input_tokens":19983,"cache_read_tokens":0,"output_tokens":849,"content":"step one"}"#,
                r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-13T16:49:10Z","input_tokens":10397,"cache_read_tokens":19984,"output_tokens":363,"content":"step two"}"#,
            ],
        );
        let read = events::read(&path, None, None, None, events::Settle::Ended).unwrap();
        let tokens: Vec<(u64, u64, u64)> = read
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Tokens {
                    input,
                    cached,
                    output,
                    ..
                } => Some((*input, *cached, *output)),
                _ => None,
            })
            .collect();
        assert_eq!(tokens, vec![(19983, 0, 849), (30381, 19984, 363)]);
    }

    #[test]
    fn tool_call_timings_canceled_responses_and_errors_are_accurate() {
        let tmp = TempRoot::new("call-timing-and-errors");
        let id = "timing-1";
        let ms = |ts: &str| events::millis(ts).unwrap();

        // Write prompt + PLANNER_RESPONSE (18s thinking before tools start).
        let path = tmp.write_transcript(
            id,
            &[
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-25T12:00:00Z","content":"<USER_REQUEST>run checks</USER_REQUEST>"}"#,
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T12:00:01Z","thinking":"planning","tool_calls":[{"name":"run_command","args":{"CommandLine":"echo ok"}},{"name":"read_file","args":{"Path":"/missing"}},{"name":"run_command","args":{"CommandLine":"sleep 60"}},{"name":"read_file","args":{"Path":"/canceled"}}]}"#,
            ],
        );

        // Before GENERIC steps land, no premature CallBegan is emitted (prevents orphan calls
        // and wrong thinking-time timestamps).
        let poll1 = events::read(&path, None, None, None, events::Settle::Hold).unwrap();
        assert!(
            !poll1
                .events
                .iter()
                .any(|e| matches!(e, Event::CallBegan { .. } | Event::CallEnded { .. })),
            "expected no calls before GENERIC steps: {:?}",
            poll1.events
        );

        // Old v1 cursors are rejected so the runtime re-reads with v2 semantics.
        let v1_cursor = poll1.cursor.replace(r#""v":2"#, r#""v":1"#);
        assert!(events::read(&path, None, Some(&v1_cursor), None, events::Settle::Hold).is_err());

        // Append GENERIC results:
        // - step 2: DONE with Created At (+01:00 offset) and Completed At (1s actual runtime,
        //   after 18s of model thinking from 12:00:01Z -> 12:00:19Z).
        // - step 3: ERROR with body text -> ok=false, error=first line.
        // - step 4: RUNNING (background task: Created At only, no Completed At) -> falls back
        //   to GENERIC.created_at (0s launch).
        // - step 5: CANCELED with no headers -> falls back to GENERIC.created_at, ok=false,
        //   error="Step was canceled".
        tmp.append_transcript(
            id,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T12:00:19Z","content":"Created At: 2026-12-25T13:00:19+01:00\nCompleted At: 2026-12-25T13:00:20+01:00\nok\nsecond line"}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"ERROR","created_at":"2026-12-25T12:00:19Z","error":"file does not exist","content":"Created At: 2026-12-25T13:00:19+01:00\nCompleted At: 2026-12-25T13:00:21+01:00\nEncountered error in step execution: file does not exist\ndetails"}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":4,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-25T12:00:19Z","content":"Created At: 2026-12-25T13:00:19+01:00\nTool is running as a background task"}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":5,"source":"MODEL","type":"GENERIC","status":"CANCELED","created_at":"2026-12-25T12:00:22Z","content":"Step was canceled"}"#,
        );
        // CANCELED PLANNER_RESPONSE with aborted tool_calls must still record tokens/thinking,
        // emit zero CallBegan, and settle as Interrupted (not Finished) on next USER_INPUT.
        tmp.append_transcript(
            id,
            r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"2026-12-25T12:00:25Z","thinking":"aborted thought","input_tokens":100,"cache_read_tokens":50,"output_tokens":10,"tool_calls":[{"name":"run_command","args":{"CommandLine":"never-ran"}}]}"#,
        );
        tmp.append_transcript(
            id,
            r#"{"step_index":7,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-25T12:00:30Z","content":"<USER_REQUEST>retry</USER_REQUEST>"}"#,
        );
        // CANCELED PLANNER_RESPONSE with empty tool_calls must also settle Interrupted.
        tmp.append_transcript(
            id,
            r#"{"step_index":8,"source":"MODEL","type":"PLANNER_RESPONSE","status":"CANCELED","created_at":"2026-12-25T12:00:31Z","thinking":"stopped early"}"#,
        );

        let poll2 = events::read(
            &path,
            None,
            Some(&poll1.cursor),
            None,
            events::Settle::Ended,
        )
        .unwrap();

        let began: Vec<(&str, u64)> = poll2
            .events
            .iter()
            .filter_map(|e| match e {
                Event::CallBegan { at, call } => Some((call.id.as_str(), *at)),
                _ => None,
            })
            .collect();
        assert_eq!(
            began,
            vec![
                ("2", ms("2026-12-25T12:00:19Z")),
                ("3", ms("2026-12-25T12:00:19Z")),
                ("4", ms("2026-12-25T12:00:19Z")),
                ("5", ms("2026-12-25T12:00:22Z")),
            ],
            "CallBegan uses Created At (falling back to GENERIC.created_at) and skips CANCELED responses"
        );

        let ended: Vec<(&str, u64, bool, Option<&str>)> = poll2
            .events
            .iter()
            .filter_map(|e| match e {
                Event::CallEnded {
                    at, id, ok, error, ..
                } => Some((id.as_str(), *at, *ok, error.as_deref())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ended,
            vec![
                ("2", ms("2026-12-25T12:00:20Z"), true, None),
                (
                    "3",
                    ms("2026-12-25T12:00:21Z"),
                    false,
                    Some("Encountered error in step execution: file does not exist")
                ),
                ("4", ms("2026-12-25T12:00:19Z"), true, None),
                (
                    "5",
                    ms("2026-12-25T12:00:22Z"),
                    false,
                    Some("Step was canceled")
                ),
            ]
        );

        // Tokens from CANCELED PLANNER_RESPONSE are preserved.
        assert!(poll2.events.iter().any(|e| matches!(
            e,
            Event::Tokens {
                input: 150,
                cached: 50,
                output: 10,
                ..
            }
        )));
        // Both turns ending on CANCELED PLANNER_RESPONSE settle as Interrupted, never Finished.
        assert_eq!(ends(&poll2.events), ["Interrupted", "Interrupted"]);
    }

    #[test]
    fn with_workspaces_lists_session_state_conversations() {
        let base = std::env::temp_dir().join(format!("steery-agy-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let host_root = base.join("host/.gemini/antigravity-cli");
        let config = base.join("config");
        let ws = "0199e2a0-1111-7000-8000-000000000001";
        let id = "0199e2a0-2222-7000-8000-000000000007";
        let ws_root = config
            .join("session-state")
            .join(ws)
            .join(".gemini/antigravity-cli");
        std::fs::create_dir_all(ws_root.join(DRIVEN)).unwrap();
        std::fs::write(ws_root.join(DRIVEN).join(id), b"").unwrap();
        let transcript = ws_root.join(BRAIN).join(id).join(TRANSCRIPT);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            "{\"step_index\":0,\"source\":\"USER\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-28T12:00:00Z\",\"content\":\"hello agy ws\"}\n",
        )
        .unwrap();
        let db = Connection::open(ws_root.join(DATABASE)).unwrap();
        db.execute(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, last_modified_time TEXT, workspace_uris TEXT, parent_conversation_id TEXT, agent_name TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'ws session', '2026-12-28T12:00:10Z', '[]', '', '')",
            [id],
        )
        .unwrap();
        drop(db);

        let store = Store::new(&host_root).with_workspaces(&config);
        let listed = store.list(List::default());
        assert!(listed.complete);
        assert!(listed.sessions.iter().any(|s| s.external_id == id));
        let located = store
            .locate(Locate {
                external_id: id.to_owned(),
            })
            .expect("workspace conversation located");
        assert_eq!(
            located.session.transcripts,
            vec![transcript.canonicalize().unwrap()]
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn workspace_state_keeps_newest_row_dedups_host_root_evicts_removed_and_finds_subagent_lead() {
        let base = std::env::temp_dir().join(format!("steery-agy-ws-dedup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let config = base.join("config");
        let ws_a = "0199e2a0-1111-7000-8000-00000000000a";
        let ws_b = "0199e2a0-1111-7000-8000-00000000000b";
        let root_a = config
            .join("session-state")
            .join(ws_a)
            .join(".gemini/antigravity-cli");
        let root_b = config
            .join("session-state")
            .join(ws_b)
            .join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();

        let shared_id = "0199e2a0-3333-7000-8000-000000000001";
        let child_id = "0199e2a0-3333-7000-8000-000000000002";
        drove(&root_a, shared_id).unwrap();
        drove(&root_b, shared_id).unwrap();

        let write_db = |root: &Path, title: &str, modified: &str| {
            let db = Connection::open(root.join(DATABASE)).unwrap();
            db.execute(
                "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, last_modified_time TEXT, workspace_uris TEXT, parent_conversation_id TEXT, agent_name TEXT)",
                [],
            )
            .unwrap();
            db.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, '[]', '', '')",
                rusqlite::params![shared_id, title, modified],
            )
            .unwrap();
        };
        // `root_a` sorts before `root_b` but has the NEWER row; `root_b` must not overwrite it.
        write_db(&root_a, "newer in a", "2026-12-29 12:00:00.000000+00:00");
        write_db(&root_b, "older in b", "2026-12-28 12:00:00.000000+00:00");

        // Sub-agent metadata exists under `root_a`'s lead brain dir before `child_id` is in DB.
        let sub_meta = root_a
            .join(BRAIN)
            .join(shared_id)
            .join(SUBAGENTS)
            .join(format!("{child_id}.json"));
        std::fs::create_dir_all(sub_meta.parent().unwrap()).unwrap();
        std::fs::write(&sub_meta, r#"{"state":"SUBAGENT_STATE_ALIVE"}"#).unwrap();

        // Point host root at `root_a` through a symlink so canonicalization dedups it cleanly.
        let host_link = base.join("host-symlink");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root_a, &host_link).unwrap();

        let store = Store::new(&host_link).with_workspaces(&config);
        let (all_roots, whole) = store.all_roots();
        assert!(whole);
        assert_eq!(
            all_roots.len(),
            2,
            "canonicalized host symlink must deduplicate against root_a: {all_roots:?}"
        );

        let listed = store.list(List::default());
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].title.as_deref(), Some("newer in a"));
        assert_eq!(
            store.root_for(shared_id),
            Some(root_a.canonicalize().unwrap())
        );
        assert_eq!(store.lead(child_id).as_deref(), Some(shared_id));
        assert_eq!(lock(&store.inner.indexes).len(), 2);

        // Removing `ws_b` evicts its cached index from `self.inner.indexes`.
        std::fs::remove_dir_all(config.join("session-state").join(ws_b)).unwrap();
        let _ = store.list(List::default());
        assert_eq!(
            lock(&store.inner.indexes).len(),
            1,
            "removed workspace root must be evicted from indexes cache"
        );

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn store_rejects_traversing_ids_and_symlinks_across_all_helpers() {
        let base = std::env::temp_dir().join(format!(
            "steery-agy-store-confinement-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let host_root = base.join("host/.gemini/antigravity-cli");
        let config = base.join("config");
        let ws = "0199e2a0-1111-7000-8000-000000000099";
        let ws_root = config
            .join("session-state")
            .join(ws)
            .join(".gemini/antigravity-cli");
        let outside = base.join("outside");
        std::fs::create_dir_all(&host_root).unwrap();
        std::fs::create_dir_all(&ws_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // External target files outside any Antigravity root.
        let victim_file = outside.join("victim.txt");
        std::fs::write(&victim_file, "precious-content").unwrap();
        let victim_db = outside.join("victim.db");
        let conn = Connection::open(&victim_db).unwrap();
        conn.execute(
            "create table steps (idx integer primary key, step_type integer, step_payload blob)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into steps values (1, 14, ?1)",
            [b"secret\nDelivery reference: steery-delivery:landing.leak".as_slice()],
        )
        .unwrap();
        drop(conn);
        let victim_transcript = outside.join("victim_transcript.jsonl");
        std::fs::write(
            &victim_transcript,
            "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-28T12:00:00Z\",\"content\":\"<USER_REQUEST>secret</USER_REQUEST>\"}\n{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"created_at\":\"2026-12-28T12:00:05Z\",\"content\":\"done\"}\n",
        )
        .unwrap();
        let victim_subagent = outside.join("victim_subagent.json");
        std::fs::write(
            &victim_subagent,
            r#"{"subagentDescriptor":{"role":"leaked-role"},"state":"SUBAGENT_STATE_KILLED"}"#,
        )
        .unwrap();

        // Plant a malicious conversation_id row in DB to verify index filtering.
        let sum_db = Connection::open(host_root.join(DATABASE)).unwrap();
        sum_db
            .execute(
                "create table conversation_summaries (conversation_id text primary key, title text, last_modified_time text, workspace_uris text, parent_conversation_id text, agent_name text)",
                [],
            )
            .unwrap();
        sum_db
            .execute(
                "insert into conversation_summaries values ('../../evil', 'evil', '2026-12-29 12:00:00.000000+00:00', '[]', '', '')",
                [],
            )
            .unwrap();
        drop(sum_db);

        let store = Store::new(&host_root).with_workspaces(&config);
        assert!(store.list(List::default()).sessions.is_empty());

        let outside_db_stem = outside.join("victim").to_string_lossy().into_owned();
        let outside_file_str = victim_file.to_string_lossy().into_owned();
        let too_long = "a".repeat(MAX_ID_LEN + 1);
        let bad_ids = [
            "",
            ".",
            "..",
            ".hidden",
            "-flag",
            "../../outside/victim",
            "a/b",
            "a\\b",
            "bad\0id",
            "bad id",
            outside_db_stem.as_str(),
            outside_file_str.as_str(),
            too_long.as_str(),
        ];
        for bad in bad_ids {
            assert_eq!(safe_conversation_id(bad), None, "must reject `{bad}`");
            assert_eq!(store.root_for(bad), None, "root_for must reject `{bad}`");
            assert_eq!(store.transcript(bad), None);
            assert_eq!(store.existing_transcript(bad), None);
            assert_eq!(store.steps(bad), None);
            assert_eq!(store.existing_steps(bad), None);
            assert_eq!(store.existing_lock(bad), None);
            assert_eq!(store.existing_driven_lock(bad), None);
            assert!(!store.presence_running(bad));
            assert!(!store.driven_running(bad));
            assert_eq!(store.lead(bad), None);
            assert!(store.idle(bad, 1000).is_none());
            assert!(store.failure(bad).is_none());
            assert_eq!(store.folder(bad).unwrap(), None);
            assert!(drove(&host_root, bad).is_err(), "drove must reject `{bad}`");
            assert!(hold(&host_root, bad).is_err(), "hold must reject `{bad}`");
        }
        assert!(
            lock(&store.inner.roots).is_empty(),
            "invalid ids must never populate root cache"
        );
        assert_eq!(
            std::fs::read_to_string(&victim_file).unwrap(),
            "precious-content",
            "drove/hold must never truncate or overwrite external files"
        );

        // Symlink confinement tests with a valid UUID id.
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let sym_id = "0199e2a0-4444-7000-8000-000000000001";
            let sym_transcript_id = "0199e2a0-4444-7000-8000-000000000004";
            let lead_id = "0199e2a0-4444-7000-8000-000000000002";

            // 1. Symlinked step DB, presence lock, and subagent JSON (no real brain/<id> dir).
            std::fs::create_dir_all(ws_root.join(STEPS)).unwrap();
            symlink(&victim_db, ws_root.join(STEPS).join(format!("{sym_id}.db"))).unwrap();

            std::fs::create_dir_all(ws_root.join(PRESENCE)).unwrap();
            let locked_external = outside.join("external.lock");
            let ext_lock_file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&locked_external)
                .unwrap();
            {
                use std::os::fd::AsRawFd as _;
                assert_eq!(
                    unsafe {
                        libc::flock(ext_lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB)
                    },
                    0
                );
            }
            symlink(
                &locked_external,
                ws_root.join(PRESENCE).join(format!("{sym_id}.lock")),
            )
            .unwrap();

            let sub_dir = ws_root
                .join(BRAIN)
                .join(lead_id)
                .join(".system_generated/subagents");
            std::fs::create_dir_all(&sub_dir).unwrap();
            symlink(&victim_subagent, sub_dir.join(format!("{sym_id}.json"))).unwrap();

            // `find_artifact_root` must ignore symlinks and never cache `sym_id -> ws_root`.
            assert_eq!(
                find_artifact_root(
                    std::slice::from_ref(&ws_root),
                    ConversationId::parse(sym_id).unwrap()
                ),
                None
            );
            assert_eq!(store.existing_transcript(sym_id), None);
            assert_eq!(store.existing_steps(sym_id), None);
            assert_eq!(store.existing_lock(sym_id), None);
            assert!(!store.presence_running(sym_id));
            assert!(store.idle(sym_id, 1000).is_none());
            assert!(store.failure(sym_id).is_none());
            assert_eq!(store.lead(sym_id), None);
            assert!(!store.subagent_meta(lead_id, sym_id).killed);
            assert_eq!(store.subagent_meta(lead_id, sym_id).role, None);
            assert!(!lock(&store.inner.roots).contains_key(sym_id));

            // 1b. Symlinked leaf transcript inside a real `brain/<id>/.system_generated/logs` dir.
            let sym_logs = ws_root
                .join(BRAIN)
                .join(sym_transcript_id)
                .join(".system_generated/logs");
            std::fs::create_dir_all(&sym_logs).unwrap();
            symlink(&victim_transcript, sym_logs.join("transcript_full.jsonl")).unwrap();
            assert_eq!(store.transcript(sym_transcript_id), None);
            assert_eq!(store.existing_transcript(sym_transcript_id), None);
            assert!(store.idle(sym_transcript_id, 1000).is_none());
            assert!(store.failure(sym_transcript_id).is_none());

            // 2. Symlinked intermediate `brain/<id>` dir must also be rejected in both ws and host roots.
            let dir_sym_id = "0199e2a0-4444-7000-8000-000000000003";
            symlink(&outside, ws_root.join(BRAIN).join(dir_sym_id)).unwrap();
            assert_eq!(
                find_artifact_root(
                    std::slice::from_ref(&ws_root),
                    ConversationId::parse(dir_sym_id).unwrap()
                ),
                None
            );
            assert_eq!(store.existing_transcript(dir_sym_id), None);
            std::fs::create_dir_all(host_root.join(BRAIN)).unwrap();
            symlink(&outside, host_root.join(BRAIN).join(dir_sym_id)).unwrap();
            assert_eq!(store.transcript(dir_sym_id), None);
            assert_eq!(store.existing_transcript(dir_sym_id), None);

            // 3. Symlinked `steery/driven/<id>` file and symlinked `steery/driven` dir must fail closed.
            let driven_dir = host_root.join(DRIVEN);
            std::fs::create_dir_all(&driven_dir).unwrap();
            symlink(&victim_file, driven_dir.join(sym_id)).unwrap();
            assert!(
                drove(&host_root, sym_id).is_err(),
                "drove must refuse symlink target"
            );
            assert_eq!(
                std::fs::read_to_string(&victim_file).unwrap(),
                "precious-content"
            );

            let running_dir = host_root.join("steery/running");
            std::fs::create_dir_all(&running_dir).unwrap();
            symlink(&victim_file, running_dir.join(format!("{sym_id}.lock"))).unwrap();
            assert!(
                hold(&host_root, sym_id).is_err(),
                "hold must refuse symlink target"
            );
            assert_eq!(
                std::fs::read_to_string(&victim_file).unwrap(),
                "precious-content"
            );

            // Symlinked `steery/driven` directory itself must be rejected.
            let sym_root = base.join("sym-root");
            std::fs::create_dir_all(sym_root.join("steery")).unwrap();
            symlink(&outside, sym_root.join("steery/driven")).unwrap();
            assert!(drove(&sym_root, sym_id).is_err());
            assert!(!outside.join(sym_id).exists());

            drop(ext_lock_file);
        }

        std::fs::remove_dir_all(&base).unwrap();
    }
}
