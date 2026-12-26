//! Codex's conversations, from its rollouts: `<CODEX_HOME>/sessions/<yyyy>/<mm>/<dd>/
//! rollout-<started-at>-<thread>.jsonl`.
//!
//! A rollout opens with `session_meta`: the thread's own `id`, the conversation its person
//! is in (`session_id`, equal to `id` except in a sub-agent's), its folder, what started it
//! (`originator`, `source`), and where it came from: `forked_from_id`, and `history_base
//! {thread_id, end_byte_offset}`, the rollout whose first bytes are this thread's history
//! (Codex 0.162: a fork names its parent there and copies nothing). A rollout continued in
//! another file is a shard of the same thread whose `history_base` names the thread itself.
//! A sub-agent's rollout is filed beside its lead's, under the same name pattern.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read as _, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use steery_driver_common::lines::{BATCH, Line, RECORD, capped, consumed, first_whole};
use steery_driver_common::quiet::{Memo, Quiet, Stamp};
use steery_sdk::wire::harness::{
    Event, Events, List, Listed, Locate, Located, Read, Session, SubAgent,
};
use steery_sdk::Error;

use crate::events::{self, Place, State, stamped, text};
use crate::tail::Tail;
use crate::words;

/// How many opening records are read for the first thing a person asked.
const OPENING: usize = 64;
/// How many threads up a history is followed.
const DEPTH: usize = 8;
/// The longest title and sub-agent task said.
const TASK: usize = 200;

/// Codex's conversations here: its home, the rollouts its moments named, every rollout
/// by the thread it is, and the index the last `sessions/list` filed them by; each
/// rollout's opening; the reads that said nothing, and where each thread's newest records
/// say it stands.
pub struct Store {
    root: PathBuf,
    workspaces: Option<PathBuf>,
    named: Mutex<BTreeSet<PathBuf>>,
    index: Mutex<Option<Arc<Index>>>,
    listed: Mutex<Option<Arc<Index>>>,
    heads: Mutex<HashMap<PathBuf, Kept>>,
    quiet: Quiet,
    latest: Memo<String, Tail>,
}

/// Every rollout here, in the order the folders listed them, and the thread each is:
/// kept while every folder below `sessions`, and the folder of each rollout named outside
/// it, stands as stamped, so a call about one thread looks at that thread's rollouts
/// alone. A rollout's thread is its first record's, which Codex never rewrites; one whose
/// first record is not yet whole is looked at again on every call, and the index is made
/// again once it changed. Measured 2026-10-17 on a Mac with 915 rollouts: listing them all
/// took 12 ms, and `held` did it three times.
struct Index {
    files: Vec<PathBuf>,
    /// Each thread's rollouts, by where they are in `files`.
    by_id: HashMap<String, Vec<usize>>,
    /// Rollouts whose thread is not known for good, by where they are in `files`, each as
    /// it stood before it was read.
    unsettled: Vec<(usize, Option<Stamp>)>,
    /// Each folder rollouts were listed or named in, stamped before it was listed: none
    /// where one could not be, and the index is then made again on every call.
    folders: Option<Vec<(PathBuf, Stamp)>>,
    /// Every folder was read whole.
    complete: bool,
}

/// A rollout's opening as last read: the file it was read from, by its device and inode,
/// how long that file was then, and whether the opening is whole (`Opening::whole`).
struct Kept {
    dev: u64,
    ino: u64,
    len: u64,
    opening: Opening,
}

/// What a rollout's opening says, and whether more of the file could change it: an
/// opening is whole once it found the first thing a person asked, or read every record
/// of the opening ([`OPENING`]) without reaching the end of the file. Once its first
/// record is read (`settled`), the thread it says the rollout is never changes.
#[derive(Clone)]
struct Opening {
    head: Head,
    whole: bool,
    settled: bool,
}

/// What a rollout's opening says.
#[derive(Debug, Clone, Default)]
pub struct Head {
    pub id: Option<String>,
    /// The conversation its person is in.
    pub session_id: Option<String>,
    pub born: Option<u64>,
    pub first_at: Option<u64>,
    pub cwd: Option<PathBuf>,
    pub originator: Option<String>,
    pub source: Option<String>,
    pub forked_from: Option<String>,
    /// `history_base`: the thread whose rollout's first bytes are this one's history.
    pub base: Option<(String, u64)>,
    /// A sub-agent's: the thread that spawned it, and what Codex calls it.
    pub spawned_by: Option<String>,
    pub nickname: Option<String>,
    /// The first thing a person asked, in one line.
    pub asked: Option<String>,
}

impl Head {
    /// A shard continuing its own thread.
    fn continues(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|(thread, _)| Some(thread) == self.id.as_ref())
    }

    /// The thread this one was forked from.
    pub(crate) fn parent(&self) -> Option<&str> {
        let own = self.id.as_deref();
        self.forked_from
            .as_deref()
            .or(self.base.as_ref().map(|(thread, _)| thread.as_str()))
            .filter(|parent| !parent.is_empty() && Some(*parent) != own)
    }

    /// A thread of a conversation it is not the first of: a sub-agent's, or one Codex runs for
    /// itself (`/review`, its guardian reviewer, a compaction), which share their lead's.
    pub(crate) fn sub_agent(&self) -> bool {
        self.session_id
            .as_ref()
            .zip(self.id.as_ref())
            .is_some_and(|(conversation, own)| conversation != own)
    }
}

/// One rollout as filed: its path, when it last changed, its opening, and the file as it
/// stood before its opening was read.
#[derive(Clone)]
struct Filed {
    file: PathBuf,
    modified: u64,
    head: Head,
    /// Its first record is read: the thread it is is known for good.
    settled: bool,
    stamp: Option<Stamp>,
}

/// Every rollout here by the thread it is, and whether every rollout was read.
struct Threads {
    by_id: BTreeMap<String, Vec<Filed>>,
    complete: bool,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            workspaces: None,
            named: Mutex::new(BTreeSet::new()),
            index: Mutex::new(None),
            listed: Mutex::new(None),
            heads: Mutex::new(HashMap::new()),
            quiet: Quiet::default(),
            latest: Memo::default(),
        }
    }

    pub fn with_workspaces(mut self, config: &Path) -> Self {
        self.workspaces = Some(config.join("session-state"));
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `sessions/list`.
    pub fn list(&self, list: List) -> Listed {
        self.remember(&list.transcripts);
        let index = self.index();
        let threads = self.threads_in(&index);
        let mut complete = threads.complete;
        let mut excluded = Vec::new();
        let mut subs: BTreeMap<String, Vec<SubAgent>> = BTreeMap::new();
        let mut sessions = Vec::new();
        // An answer kept is given again only while the rollouts it stood on are still those
        // its thread and its history's threads are filed at.
        self.quiet.keep(|external_id, sub_agent, at| {
            stood_at(
                &threads,
                sub_agent.unwrap_or(external_id),
                sub_agent.is_none(),
            )
            .is_some_and(|stood| stood == at)
        });
        self.latest
            .keep(|id, at| stood_at(&threads, id, true).is_some_and(|stood| stood == at));
        for (id, filed) in &threads.by_id {
            let head = &newest(filed).head;
            if head.sub_agent() {
                excluded.push(id.clone());
                if let Some(conversation) = &head.session_id {
                    subs.entry(conversation.clone())
                        .or_default()
                        .push(sub_agent(id, conversation, filed));
                }
                continue;
            }
            if headless(head) {
                excluded.push(id.clone());
                continue;
            }
            match session(id, filed) {
                Some(session) => sessions.push(session),
                None => complete = false,
            }
        }
        for session in &mut sessions {
            if let Some(mut found) = subs.remove(&session.external_id) {
                found.sort_by(|a, b| {
                    a.started_at
                        .cmp(&b.started_at)
                        .then_with(|| a.external_id.cmp(&b.external_id))
                });
                session.sub_agents = found;
            }
        }
        sessions.retain(|session| {
            list.seen_since
                .is_none_or(|since| session.updated_at >= since)
        });
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        *self.listed.lock().unwrap_or_else(|e| e.into_inner()) =
            (index.complete && threads.complete).then_some(index);
        Listed {
            sessions,
            excluded,
            complete,
            cursor: None,
            after: None,
            gone: Vec::new(),
        }
    }

    /// `sessions/locate`.
    pub fn locate(&self, locate: Locate) -> Result<Located, Error> {
        let threads = self.threads_in(&self.index());
        let filed = family_in(&threads, &locate.external_id)?;
        let head = &newest(filed).head;
        if head.sub_agent() || headless(head) {
            return Err(Error::refused(steery_sdk::refusal::Word::Gone, format!(
                "{} is not a conversation that a person is in",
                locate.external_id
            )));
        }
        let mut session = session(&locate.external_id, filed).ok_or_else(|| {
            steery_driver_common::outcome::unclassified(format!(
                "more than one rollout of {} is equally current",
                locate.external_id
            ))
        })?;
        session.sub_agents = threads
            .by_id
            .iter()
            .filter(|(_, filed)| {
                let head = &newest(filed).head;
                head.sub_agent() && head.session_id.as_deref() == Some(locate.external_id.as_str())
            })
            .map(|(id, filed)| sub_agent(id, &locate.external_id, filed))
            .collect();
        Ok(Located { session })
    }

    /// `sessions/read`: the events of a conversation, or of one of its sub-agents, after a
    /// cursor. The history a thread was forked from is read first, cut where the fork
    /// took it, and a `fork` event marks where its own begins.
    ///
    /// The same read that said nothing is answered again without listing or reading a
    /// rollout ([`Quiet`]) while every rollout the answer stands on stands as it did: each
    /// rollout of the thread (the newest is the one read, and says whose sub-agent it is),
    /// each rollout of every thread its history was taken from, and each rollout whose
    /// thread is not yet known; and while `sessions/list` still files the thread and its
    /// history's threads at those rollouts, so a shard or a fork parent added anywhere lets
    /// it go. Nothing else, the time included, decides what it says.
    pub fn read(&self, read: Read) -> Result<Events, Error> {
        if let Some(cursor) = read.cursor.as_deref()
            && let Some(whole) =
                self.quiet
                    .again(&read.external_id, read.sub_agent.as_deref(), cursor)
        {
            return Ok(Events {
                cursor: cursor.to_owned(),
                events: Vec::new(),
                more: false,
                reset: false,
                whole,
                after: None,
            });
        }
        let (events, stood) = self.reading(&read)?;
        if let Some(cursor) = read.cursor.as_deref()
            && events.cursor == cursor
            && events.events.is_empty()
            && !events.more
            && !events.reset
            && let Some((stands, filed)) = stood
        {
            self.quiet.said_nothing(
                &read.external_id,
                read.sub_agent.as_deref(),
                stands,
                filed,
                cursor,
                events.whole,
            );
        }
        Ok(events)
    }

    /// What the events within `tail` bytes of the end of conversation `id`'s history say
    /// of it now ([`Tail`]), kept as a quiet read is ([`Store::read`]) and made again only
    /// once one of the rollouts it stood on changed. Measured 2026-10-17 on a Mac with 146
    /// conversations: `idle` read each one's tail on every call, 7 ms a call, and a sweep
    /// waited 1 s on them.
    pub fn latest(&self, id: &str, tail: u64) -> Result<Tail, Error> {
        if let Some(said) = self.latest.get(id, |said| Some(said.clone())) {
            return Ok(said);
        }
        let (events, stood) = self.reading(&Read {
            external_id: id.to_owned(),
            sub_agent: None,
            cursor: None,
            tail: Some(tail),
        })?;
        let said = Tail::of(&events.events);
        if let Some((stands, filed)) = stood {
            self.latest.put(id.to_owned(), stands, filed, said.clone());
        }
        Ok(said)
    }

    /// [`Store::read`] made: its events, and the rollouts they stood on, each stamped before
    /// it was read, with those the conversation was filed at; none where one could not be
    /// stamped.
    #[allow(clippy::type_complexity)]
    fn reading(
        &self,
        read: &Read,
    ) -> Result<(Events, Option<(Vec<(PathBuf, Stamp)>, Vec<PathBuf>)>), Error> {
        let id = read.sub_agent.as_deref().unwrap_or(&read.external_id);
        let (index, filed) = self.family_of(id)?;
        if let Some(agent) = &read.sub_agent {
            let head = &newest(&filed).head;
            if head.session_id.as_deref() != Some(read.external_id.as_str()) {
                return Err(Error::refused(steery_sdk::refusal::Word::Gone, format!("Codex has no sub-agent {agent} in {}", read.external_id)));
            }
        }
        let mut stood = Vec::new();
        let segments = segments(
            |thread| self.family(&index, thread).unwrap_or_default(),
            newest(&filed),
            read.sub_agent.is_none(),
            &mut stood,
        );
        stood.extend(filed);
        let events = read_from(&segments, read.cursor.as_deref(), read.tail)?;
        let stands = stood
            .iter()
            .map(|filed| Some((filed.file.clone(), filed.stamp?)))
            .chain(
                index
                    .unsettled
                    .iter()
                    .map(|(at, stamp)| Some((index.files[*at].clone(), (*stamp)?))),
            )
            .collect::<Option<Vec<_>>>();
        Ok((events, stands.map(|stands| (stands, paths(&stood)))))
    }

    /// Every rollout of thread `id` and the index it was found in: the last list's, while
    /// each rollout it files under `id` is still there and still that thread's, as the
    /// runtime lists before it asks anything of each conversation in a sweep; else one as
    /// the folders stand. Measured 2026-10-17 on a Mac with 915 rollouts in 45 folders:
    /// stamping every folder was a fifth of each `idle`.
    fn family_of(&self, id: &str) -> Result<(Arc<Index>, Vec<Filed>), Error> {
        let listed = self
            .listed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(index) = listed
            && let Some(filed) = self.filed_as(&index, id)
        {
            return Ok((index, filed));
        }
        let index = self.index();
        let filed = self.family(&index, id)?;
        Ok((index, filed))
    }

    /// [`Store::family`] in `index`, where every rollout it files under `id` is still that
    /// thread's; none where one is gone or another's, or `index` files none under `id`.
    fn filed_as(&self, index: &Index, id: &str) -> Option<Vec<Filed>> {
        let settled = index.by_id.get(id)?;
        let mut at: Vec<(usize, bool)> = settled
            .iter()
            .map(|at| (*at, true))
            .chain(index.unsettled.iter().map(|(at, _)| (*at, false)))
            .collect();
        at.sort_unstable();
        let mut filed = Vec::new();
        for (at, settled) in at {
            match self.filed(&index.files[at]) {
                Some(Some((thread, found))) if thread == id => filed.push(found),
                _ if settled => return None,
                _ => {}
            }
        }
        Some(filed)
    }

    /// Every rollout of thread `id`, or why there is none.
    fn family(&self, index: &Index, id: &str) -> Result<Vec<Filed>, Error> {
        let mut at: Vec<usize> = index
            .by_id
            .get(id)
            .into_iter()
            .flatten()
            .chain(index.unsettled.iter().map(|(at, _)| at))
            .copied()
            .collect();
        at.sort_unstable();
        let filed: Vec<Filed> = at
            .into_iter()
            .filter_map(|at| self.filed(&index.files[at]).flatten())
            .filter(|(thread, _)| thread == id)
            .map(|(_, filed)| filed)
            .collect();
        if filed.is_empty() {
            return Err(Error::refused(steery_sdk::refusal::Word::Gone, format!("Codex has no conversation {id} here")));
        }
        Ok(filed)
    }

    /// The newest rollout of a conversation, which a turn continues and a holder holds.
    pub fn current(&self, id: &str) -> Result<PathBuf, Error> {
        let (_, filed) = self.family_of(id)?;
        if !equally_current(&filed) {
            Ok(newest(&filed).file.clone())
        } else {
            Err(steery_driver_common::outcome::unclassified(format!("more than one rollout of {id} is equally current")))
        }
    }

    /// The folder Codex resumes a conversation in: the one its newest rollout opened in.
    pub fn place(&self, id: &str) -> Result<Option<PathBuf>, Error> {
        let (_, filed) = self.family_of(id)?;
        Ok(newest(&filed).head.cwd.clone())
    }

    /// The conversation's rollouts, oldest first.
    pub fn transcripts(&self, id: &str) -> Result<Vec<PathBuf>, Error> {
        let (_, mut filed) = self.family_of(id)?;
        filed.sort_by_key(|filed| filed.modified);
        Ok(filed.into_iter().map(|filed| filed.file).collect())
    }

    /// Keep the rollouts Codex's moments named outside its own folders.
    fn remember(&self, named: &[PathBuf]) {
        let files = named
            .iter()
            .filter(|file| file.is_absolute() && is_rollout(file))
            .filter_map(|file| file.canonicalize().ok());
        let mut kept = self.named.lock().unwrap_or_else(|e| e.into_inner());
        let before = kept.len();
        kept.extend(files);
        // A rollout named now could be a shard, or the parent, of a thread read before.
        if kept.len() > before {
            drop(kept);
            *self.index.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// Every rollout `index` files, read for its opening.
    fn threads_in(&self, index: &Index) -> Threads {
        let mut complete = index.complete;
        let mut by_id: BTreeMap<String, Vec<Filed>> = BTreeMap::new();
        for file in &index.files {
            match self.filed(file) {
                Some(Some((id, filed))) => by_id.entry(id).or_default().push(filed),
                Some(None) => {}
                None => complete = false,
            }
        }
        Threads { by_id, complete }
    }

    /// The index of every rollout here, listed again only once a folder changed.
    fn index(&self) -> Arc<Index> {
        let mut kept = self.index.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = kept.as_ref()
            && index.folders.as_ref().is_some_and(|folders| {
                folders
                    .iter()
                    .all(|(folder, stamp)| Stamp::at(folder) == Some(*stamp))
            })
            && index
                .unsettled
                .iter()
                .all(|(at, stamp)| Stamp::at(&index.files[*at]) == *stamp)
        {
            return index.clone();
        }
        let index = Arc::new(self.listed());
        *kept = (index.complete && index.folders.is_some()).then(|| index.clone());
        index
    }

    /// Every rollout here, each read for the thread it is.
    fn listed(&self) -> Index {
        let mut complete = true;
        let mut files = Vec::new();
        let mut folders = Some(Vec::new());
        let raw_sessions = self.root.join("sessions");
        // An isolated turn overlay symlinks `sessions` to its workspace's shared
        // `session-state/<ws>/.codex/sessions`. Resolve a symlinked root so rollouts keep
        // their lasting path and never duplicate the workspace walk below.
        let sessions = if raw_sessions
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            raw_sessions.canonicalize().unwrap_or(raw_sessions)
        } else {
            raw_sessions
        };
        let mut seen_roots: BTreeSet<PathBuf> = sessions.canonicalize().into_iter().collect();
        walk(&sessions, 3, &mut files, &mut folders, &mut complete);
        if let Some(base) = &self.workspaces {
            match (folders.as_mut(), Stamp::at(base)) {
                (Some(stood), Some(stamp)) => stood.push((base.clone(), stamp)),
                _ => folders = None,
            }
            match std::fs::read_dir(base) {
                Ok(entries) => {
                    for entry in entries {
                        let Ok(entry) = entry else {
                            complete = false;
                            continue;
                        };
                        if uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
                            || !entry.file_type().is_ok_and(|t| t.is_dir())
                        {
                            continue;
                        }
                        let root = crate::home::default_root(&entry.path());
                        let dir = root.join("sessions");
                        if root.symlink_metadata().is_ok_and(|m| m.is_dir())
                            && dir.symlink_metadata().is_ok_and(|m| m.is_dir())
                        {
                            match dir.canonicalize() {
                                Ok(canon) => {
                                    if seen_roots.insert(canon) {
                                        walk(&dir, 3, &mut files, &mut folders, &mut complete);
                                    }
                                }
                                Err(_) => complete = false,
                            }
                        } else if let (Some(stood), Some(stamp)) = (folders.as_mut(), Stamp::at(&entry.path())) {
                            stood.push((entry.path(), stamp));
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => complete = false,
            }
        }
        // A rollout named outside the walk joins it unless the walk found it too; the walk's
        // own paths are resolved only then, which costs a lookup of every rollout here.
        let named = self.named.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if !named.is_empty() {
            let own: BTreeSet<PathBuf> =
                files.iter().filter_map(|f| f.canonicalize().ok()).collect();
            for file in named.into_iter().filter(|file| !own.contains(file)) {
                // Its folder says when it is replaced, or once gone, back.
                if let Some(folder) = file.parent()
                    && folders
                        .as_ref()
                        .is_some_and(|stood| stood.iter().all(|(listed, _)| listed != folder))
                {
                    match (folders.as_mut(), Stamp::at(folder)) {
                        (Some(stood), Some(stamp)) => stood.push((folder.to_owned(), stamp)),
                        _ => folders = None,
                    }
                }
                files.push(file);
            }
        }
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        let mut unsettled = Vec::new();
        for (at, file) in files.iter().enumerate() {
            match self.filed(file) {
                Some(Some((id, filed))) if filed.settled => by_id.entry(id).or_default().push(at),
                Some(Some((_, filed))) => unsettled.push((at, filed.stamp)),
                // Gone, or no rollout: one put there later changes its folder.
                Some(None) | None => {}
            }
        }
        let listed: HashSet<&PathBuf> = files.iter().collect();
        self.heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|file, _| listed.contains(file));
        Index {
            files,
            by_id,
            unsettled,
            folders,
            complete,
        }
    }

    /// Rollout `file` as it stands, and the thread it is: none where it is no rollout,
    /// and nothing where it cannot be looked at.
    fn filed(&self, file: &Path) -> Option<Option<(String, Filed)>> {
        let meta = std::fs::symlink_metadata(file).ok()?;
        if !meta.file_type().is_file() {
            return Some(None);
        }
        let Some(named) = named_id(file) else {
            return Some(None);
        };
        let opening = self.opening(file, &meta);
        let id = opening.head.id.clone().unwrap_or(named);
        let modified = meta
            .modified()
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |at| at.as_millis() as u64);
        let filed = Filed {
            file: file.to_owned(),
            modified,
            head: opening.head.clone(),
            settled: opening.settled,
            stamp: Stamp::of(&meta),
        };
        self.heads.lock().unwrap_or_else(|e| e.into_inner()).insert(
            file.to_owned(),
            Kept {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                opening,
            },
        );
        Some(Some((id, filed)))
    }

    /// A rollout's opening, read again only where the file could say more of it: Codex
    /// appends below the opening and never rewrites it, so a whole opening holds for the
    /// file it was read from, and one that is not whole holds while the file has not grown.
    /// Measured 2026-10-10: 767 sub-agent rollouts that never name what a person asked were
    /// read again on every call, 0.3–1 s each, and a machine's every sweep waited minutes.
    fn opening(&self, file: &Path, meta: &std::fs::Metadata) -> Opening {
        if let Some(kept) = self
            .heads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(file)
            && kept.dev == meta.dev()
            && kept.ino == meta.ino()
            && (kept.opening.whole || kept.len == meta.len())
        {
            return kept.opening.clone();
        }
        opening(file)
    }
}

/// Every `rollout-*.jsonl` `depth` folders below `dir`, a link never followed, each folder
/// stamped into `folders` before it is listed.
fn walk(
    dir: &Path,
    depth: usize,
    out: &mut Vec<PathBuf>,
    folders: &mut Option<Vec<(PathBuf, Stamp)>>,
    complete: &mut bool,
) {
    match (folders.as_mut(), Stamp::at(dir)) {
        (Some(stood), Some(stamp)) => stood.push((dir.to_owned(), stamp)),
        _ => *folders = None,
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            *complete = false;
            return;
        }
    };
    for entry in entries {
        let Ok(entry) = entry else {
            *complete = false;
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            *complete = false;
            continue;
        };
        let path = entry.path();
        if depth > 0 && kind.is_dir() {
            walk(&path, depth - 1, out, folders, complete);
        } else if depth == 0 && kind.is_file() && is_rollout(&path) {
            out.push(path);
        }
    }
}

fn is_rollout(file: &Path) -> bool {
    file.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
}

/// The thread a rollout's name files it under: the UUID that ends it.
fn named_id(file: &Path) -> Option<String> {
    let stem = file.file_stem()?.to_str()?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    uuid::Uuid::parse_str(id).ok()?;
    Some(id.to_owned())
}

/// Every rollout of thread `id` among `threads`, or why there is none.
fn family_in<'a>(threads: &'a Threads, id: &str) -> Result<&'a [Filed], Error> {
    threads
        .by_id
        .get(id)
        .map(Vec::as_slice)
        .filter(|filed| !filed.is_empty())
        .ok_or_else(|| {
            Error::refused(steery_sdk::refusal::Word::Gone, format!("Codex has no conversation {id} here"))
        })
}

/// The rollout last written of a family.
fn newest(filed: &[Filed]) -> &Filed {
    filed
        .iter()
        .max_by_key(|filed| filed.modified)
        .expect("a family has a rollout")
}

/// Two rollouts of one thread written last at the same moment: neither is the current.
fn equally_current(filed: &[Filed]) -> bool {
    let newest = newest(filed).modified;
    filed.iter().filter(|f| f.modified == newest).count() > 1
}

/// A run nobody sits at: `codex exec`.
fn headless(head: &Head) -> bool {
    head.source.as_deref() == Some("exec")
}

/// A conversation as `sessions/list` says it; none where its current rollout is
/// ambiguous.
fn session(id: &str, filed: &[Filed]) -> Option<Session> {
    if equally_current(filed) {
        return None;
    }
    let mut ordered = filed.to_vec();
    ordered.sort_by_key(|filed| filed.modified);
    let first = ordered
        .iter()
        .find(|filed| !filed.head.continues())
        .unwrap_or(&ordered[0]);
    let last = ordered.last().expect("a family has a rollout");
    Some(Session {
        external_id: id.to_owned(),
        cwd: last.head.cwd.clone().or_else(|| first.head.cwd.clone()),
        title: ordered.iter().find_map(|filed| filed.head.asked.clone()),
        created_at: ordered
            .iter()
            .filter(|filed| !filed.head.continues())
            .filter_map(|filed| filed.head.born)
            .min(),
        updated_at: last.modified,
        transcripts: ordered.iter().map(|filed| filed.file.clone()).collect(),
        parent: first.head.parent().map(str::to_owned),
        app: first.head.originator.as_deref() == Some("Codex Desktop"),
        sub_agents: Vec::new(),
    })
}

/// A sub-agent of `conversation`, as its own rollout says.
fn sub_agent(id: &str, conversation: &str, filed: &[Filed]) -> SubAgent {
    let mut ordered = filed.to_vec();
    ordered.sort_by_key(|filed| filed.modified);
    let head = &ordered[0].head;
    SubAgent {
        external_id: id.to_owned(),
        lead: head
            .spawned_by
            .clone()
            .filter(|lead| lead != conversation && lead != id),
        name: head.nickname.clone(),
        task: head.asked.clone(),
        started_at: head.first_at.or(head.born),
        started_by: None,
        transcripts: ordered.into_iter().map(|filed| filed.file).collect(),
    }
}

/// What a rollout's opening says, and whether it is whole: it found what a person asked,
/// or read all [`OPENING`] records before the file ended.
fn opening(file: &Path) -> Opening {
    let mut found = Head::default();
    let Ok(open) = File::open(file) else {
        return Opening {
            head: found,
            whole: false,
            settled: false,
        };
    };
    let mut reader = BufReader::new(open);
    let mut line = Vec::new();
    let mut whole = true;
    let mut settled = false;
    for n in 0..OPENING {
        match capped(&mut reader, &mut line, RECORD) {
            Ok(Line::Whole) => settled = true,
            Ok(Line::Long) => {
                settled = true;
                continue;
            }
            Ok(Line::Partial) | Err(_) => {
                whole = false;
                break;
            }
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if n == 0 {
            found.first_at = stamped(&record);
        }
        let Some(payload) = record.get("payload") else {
            continue;
        };
        match text(&record, "type") {
            Some("session_meta") if found.id.is_none() && n == 0 => meta(payload, &mut found),
            Some("response_item")
                if text(payload, "type") == Some("message")
                    && text(payload, "role") == Some("user") =>
            {
                let blocks = payload
                    .get("content")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if let Some((said, _)) = events::person_words(blocks)
                    && let Some(asked) = words::asked_for(&said)
                {
                    found.asked = Some(asked.chars().take(TASK).collect());
                    break;
                }
            }
            _ => {}
        }
    }
    Opening {
        head: found,
        whole,
        settled,
    }
}

/// What a rollout's first record, its `session_meta`, says; none before it is written whole.
pub(crate) fn meta_of(file: &Path) -> Option<Head> {
    let mut reader = BufReader::new(File::open(file).ok()?);
    let mut line = Vec::new();
    if capped(&mut reader, &mut line, RECORD).ok()? != Line::Whole {
        return None;
    }
    let record = serde_json::from_slice::<Value>(&line).ok()?;
    if text(&record, "type") != Some("session_meta") {
        return None;
    }
    let mut found = Head::default();
    meta(record.get("payload")?, &mut found);
    Some(found)
}

fn meta(payload: &Value, found: &mut Head) {
    found.id = text(payload, "id")
        .filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(str::to_owned);
    found.session_id = text(payload, "session_id").map(str::to_owned);
    found.born = text(payload, "timestamp").and_then(events::millis);
    found.cwd = text(payload, "cwd")
        .map(PathBuf::from)
        .filter(|cwd| cwd.is_absolute());
    found.originator = text(payload, "originator").map(str::to_owned);
    found.source = text(payload, "source").map(str::to_owned);
    found.forked_from = text(payload, "forked_from_id")
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    found.base = payload.get("history_base").and_then(|base| {
        Some((
            text(base, "thread_id")?.to_owned(),
            base.get("end_byte_offset")?.as_u64()?,
        ))
    });
    let spawn = payload
        .pointer("/source/subagent/thread_spawn")
        .unwrap_or(&Value::Null);
    found.spawned_by = text(spawn, "parent_thread_id").map(str::to_owned);
    found.nickname = text(spawn, "agent_nickname")
        .or_else(|| text(payload, "agent_nickname"))
        .or_else(|| text(spawn, "agent_role"))
        .map(str::to_owned);
}

/// One stretch of a history: a file, read up to `end` where a later rollout took it only
/// so far, and the thread whose fork begins after it.
#[derive(Debug, Clone)]
struct Segment {
    file: PathBuf,
    end: Option<u64>,
    fork: Option<(String, u64)>,
}

/// The rollouts a read of thread `id` stands on as `threads` files them: its own, and
/// with `ancestry` those of every thread its history was taken from; none where `id` is
/// not filed.
fn stood_at(threads: &Threads, id: &str, ancestry: bool) -> Option<Vec<PathBuf>> {
    let filed = threads.by_id.get(id)?;
    let mut stood = Vec::new();
    segments(
        |thread| threads.by_id.get(thread).cloned().unwrap_or_default(),
        newest(filed),
        ancestry,
        &mut stood,
    );
    stood.extend(filed.iter().cloned());
    Some(paths(&stood))
}

/// The files of `stood`, in order, each once: what a read was filed at.
fn paths(stood: &[Filed]) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = stood.iter().map(|filed| filed.file.clone()).collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

/// The stretches a thread's history is read from, oldest first: the rollouts its
/// `history_base` names, each cut where it was taken, then its own. With `ancestry`
/// false a fork's parent is not read (a sub-agent's own work). Every rollout of each
/// thread it was taken from, as `family` finds them, joins `stood`.
fn segments(
    family: impl Fn(&str) -> Vec<Filed>,
    current: &Filed,
    ancestry: bool,
    stood: &mut Vec<Filed>,
) -> Vec<Segment> {
    let mut chain = vec![Segment {
        file: current.file.clone(),
        end: None,
        fork: None,
    }];
    let mut at = current.clone();
    for _ in 0..DEPTH {
        let Some((thread, end)) = at.head.base.clone() else {
            break;
        };
        let own = at.head.id.clone();
        let forked = own.as_deref() != Some(thread.as_str());
        if forked && !ancestry {
            break;
        }
        let filed = family(&thread);
        let base = filed
            .iter()
            .filter(|filed| filed.file != at.file && filed.modified <= at.modified)
            .max_by_key(|filed| filed.modified)
            .or_else(|| filed.iter().find(|filed| filed.file != at.file))
            .cloned();
        if forked {
            stood.extend(filed);
        }
        let Some(base) = base else {
            break;
        };
        if chain.iter().any(|segment| segment.file == base.file) {
            break;
        }
        chain.insert(
            0,
            Segment {
                file: base.file.clone(),
                end: Some(end),
                fork: forked.then(|| (thread.clone(), at.head.born.unwrap_or(0))),
            },
        );
        at = base;
    }
    // A fork whose parent's rollout is gone, or one named only by `forked_from_id`, says
    // so first: the history before it is not here.
    if ancestry && let Some(parent) = at.head.parent() {
        chain.insert(
            0,
            Segment {
                file: PathBuf::new(),
                end: Some(0),
                fork: Some((parent.to_owned(), at.head.born.unwrap_or(0))),
            },
        );
    }
    chain
}

/// Where a read stands: the stretch, the file it was by device and inode, the offset after
/// the last whole record read, and what the records so far carry on.
#[derive(Serialize, Deserialize)]
struct Cursor {
    v: u8,
    seg: usize,
    dev: u64,
    ino: u64,
    off: u64,
    #[serde(default)]
    st: State,
}

impl Cursor {
    fn parse(cursor: &str) -> Result<Self, Error> {
        let invalid = || Error::invalid(format!("this driver did not give the cursor `{cursor}`"));
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(cursor)
            .map_err(|_| invalid())?;
        let cursor: Self = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        if cursor.v != 1 {
            return Err(invalid());
        }
        Ok(cursor)
    }

    fn said(&self) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(self).expect("a cursor is JSON"))
    }
}

/// The events of a history after `cursor`, or within `tail` bytes of its end.
fn read_from(
    segments: &[Segment],
    cursor: Option<&str>,
    tail: Option<u64>,
) -> Result<Events, Error> {
    let given = cursor.map(Cursor::parse).transpose()?;
    let stat = |segment: &Segment| -> Option<(u64, u64, u64)> {
        if segment.file.as_os_str().is_empty() {
            return Some((0, 0, 0));
        }
        let meta = std::fs::metadata(&segment.file).ok()?;
        let len = segment.end.map_or(meta.len(), |end| end.min(meta.len()));
        Some((meta.dev(), meta.ino(), len))
    };
    let same = given.as_ref().filter(|cursor| {
        segments
            .get(cursor.seg)
            .and_then(stat)
            .is_some_and(|(dev, ino, len)| {
                dev == cursor.dev && ino == cursor.ino && cursor.off <= len
            })
    });
    let reset = given.is_some() && same.is_none();
    let (mut seg, mut off, mut state, whole) = match (same, tail) {
        (Some(cursor), _) => (cursor.seg, cursor.off, cursor.st.clone(), false),
        (None, Some(tail)) if !reset => {
            let last = segments.len() - 1;
            let (_, _, len) =
                stat(&segments[last]).ok_or_else(|| unreadable(&segments[last].file))?;
            (last, len.saturating_sub(tail), State::default(), false)
        }
        (None, _) => (0, 0, State::default(), true),
    };
    let from_tail = same.is_none() && !reset && tail.is_some() && off > 0;
    let mut events = Vec::new();
    let mut budget = BATCH;
    let mut more = false;
    let mut first = from_tail;
    loop {
        let segment = &segments[seg];
        let (dev, ino, len) = stat(segment).ok_or_else(|| unreadable(&segment.file))?;
        if off < len {
            let open = File::open(&segment.file).map_err(|_| unreadable(&segment.file))?;
            let (read, cut) =
                records(&open, off, len, budget, first).map_err(|_| unreadable(&segment.file))?;
            first = false;
            // Every stretch before a fork is the history it took from its parent.
            let copied = segments[seg..].iter().any(|later| later.fork.is_some());
            for (start, record) in &read.records {
                if let Some(record) = record {
                    let at = stamped(record).unwrap_or(0);
                    state
                        .read(
                            &Place {
                                segment: seg,
                                offset: *start,
                                at,
                                copied,
                                record,
                            },
                            &mut events,
                        )
                        .map_err(|line| {
                            steery_driver_common::outcome::unclassified(format!("{}: {line}", segment.file.display()))
                        })?;
                }
            }
            budget = budget.saturating_sub(read.through - off);
            off = read.through;
            if cut || budget == 0 {
                more = off < len || seg + 1 < segments.len();
                return Ok(answer(
                    seg, dev, ino, off, state, events, more, reset, whole,
                ));
            }
            if off < len {
                // A record still being written ends this read.
                return Ok(answer(
                    seg, dev, ino, off, state, events, false, reset, whole,
                ));
            }
        }
        if seg + 1 == segments.len() {
            return Ok(answer(
                seg, dev, ino, off, state, events, more, reset, whole,
            ));
        }
        if let Some((parent, at)) = &segment.fork {
            state.settle(&mut events);
            events.push(Event::Fork {
                at: *at,
                parent: parent.clone(),
            });
            // What the parent ran on is not the fork's to keep saying.
            state = State::default();
        }
        seg += 1;
        off = 0;
    }
}

#[allow(clippy::too_many_arguments)]
fn answer(
    seg: usize,
    dev: u64,
    ino: u64,
    off: u64,
    mut st: State,
    mut events: Vec<Event>,
    more: bool,
    reset: bool,
    whole: bool,
) -> Events {
    // A read ends on what it read: a compaction Codex has not yet counted is said as it is.
    st.settle(&mut events);
    Events {
        cursor: Cursor {
            v: 1,
            seg,
            dev,
            ino,
            off,
            st,
        }
        .said(),
        events,
        more,
        reset,
        whole,
        after: None,
    }
}

fn unreadable(file: &Path) -> Error {
    steery_driver_common::outcome::unclassified(format!("the driver cannot read {}", file.display()))
}

/// The whole records read, each with where it starts, and where the read stopped.
struct Records {
    records: Vec<(u64, Option<Value>)>,
    through: u64,
}

/// The whole records from `start` up to `length`, at most `budget` bytes of them, and
/// whether whole records remain past them. `align` skips to the first record that begins
/// after `start`, for a tail.
fn records(
    open: &File,
    start: u64,
    length: u64,
    budget: u64,
    align: bool,
) -> std::io::Result<(Records, bool)> {
    let mut file = open;
    let mut at = if align {
        first_whole(open, start, length)?
    } else {
        start
    };
    file.seek(SeekFrom::Start(at))?;
    let total = length - at;
    let mut reader = BufReader::with_capacity(1 << 16, file.take(total));
    let from = at;
    let mut records = Vec::new();
    let mut line = Vec::new();
    loop {
        if at - from >= budget {
            return Ok((
                Records {
                    records,
                    through: at,
                },
                at < length,
            ));
        }
        let kind = capped(&mut reader, &mut line, RECORD)?;
        let end = from + consumed(&reader, total);
        match kind {
            Line::Partial => {
                return Ok((
                    Records {
                        records,
                        through: at,
                    },
                    false,
                ));
            }
            Line::Long => records.push((at, None)),
            Line::Whole => records.push((at, serde_json::from_slice(&line).ok())),
        }
        at = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use steery_sdk::wire::harness::{Compactor, Voice};

    fn home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("steery-codex-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(home.join("sessions/2026/09/28")).unwrap();
        home
    }

    fn write(file: &Path, records: &[Value], touched: std::time::SystemTime) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let lines: String = records.iter().map(|r| format!("{r}\n")).collect();
        std::fs::write(file, lines).unwrap();
        File::options()
            .write(true)
            .open(file)
            .unwrap()
            .set_modified(touched)
            .unwrap();
    }

    fn meta(id: &str, session: &str, born: &str, extra: Value) -> Value {
        let mut payload =
            json!({"id": id, "session_id": session, "cwd": "/tmp/w", "timestamp": born});
        for (key, value) in extra.as_object().unwrap() {
            payload[key] = value.clone();
        }
        json!({"type": "session_meta", "timestamp": born, "payload": payload})
    }

    fn ago(seconds: u64) -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_secs(seconds)
    }

    /// Codex continuation shards report one conversation: its current rollout last, its
    /// birth the original's.
    #[test]
    fn codex_shards_report_one_conversation_with_original_birth() {
        let home = home();
        let native = "11111111-1111-4111-8111-111111111111";
        let suffix = "22222222-2222-4222-8222-222222222222";
        let dir = home.join("session-state").join(native).join(".codex/sessions/2026/09/28");
        let original = dir.join(format!("rollout-2026-09-28T10-00-00-{native}.jsonl"));
        write(
            &original,
            &[meta(native, native, "2026-09-20T10:00:00Z", json!({}))],
            ago(7200),
        );
        let latest = dir.join(format!(
            "rollout-2026-09-28T11-00-00-{native}_{suffix}.jsonl"
        ));
        write(
            &latest,
            &[meta(
                native,
                native,
                "2026-09-26T10:00:00Z",
                json!({"cwd": "/tmp/current", "history_base": {"thread_id": native, "end_byte_offset": 42}}),
            )],
            ago(60),
        );
        let store = Store::new(home.clone()).with_workspaces(&home);
        let listed = store.list(List::default());
        assert!(listed.complete);
        let [session] = listed.sessions.as_slice() else {
            panic!("{listed:#?}")
        };
        assert_eq!(session.external_id, native);
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/tmp/current")));
        assert_eq!(session.created_at, events::millis("2026-09-20T10:00:00Z"));
        assert_eq!(session.transcripts, vec![original, latest.clone()]);
        assert_eq!(store.current(native).unwrap(), latest);
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A turn overlay whose `sessions` symlinks to `session-state/<ws>/.codex/sessions`
    /// indexes each rollout once instead of rejecting it as equally current with itself.
    #[test]
    fn symlinked_overlay_sessions_do_not_duplicate_workspace_rollouts() {
        let base = home();
        let workspace = "11111111-1111-4111-8111-111111111111";
        let thread = "44444444-4444-4444-8444-444444444444";
        let shared_sessions = base
            .join("config/session-state")
            .join(workspace)
            .join(".codex/sessions");
        let rollout = shared_sessions
            .join("2026/12/26")
            .join(format!("rollout-2026-12-26T15-00-00-{thread}.jsonl"));
        write(
            &rollout,
            &[meta(thread, thread, "2026-12-26T15:00:00Z", json!({"cwd": "/tmp"}))],
            ago(30),
        );
        let overlay = base.join("overlay");
        std::fs::create_dir_all(&overlay).unwrap();
        std::os::unix::fs::symlink(&shared_sessions, overlay.join("sessions")).unwrap();

        let store = Store::new(overlay).with_workspaces(&base.join("config"));
        let canonical = rollout.canonicalize().unwrap();
        assert_eq!(store.current(thread).unwrap(), canonical);
        let located = store
            .locate(Locate {
                external_id: thread.into(),
            })
            .unwrap();
        assert_eq!(located.session.transcripts, vec![canonical.clone()]);
        let listed = store.list(List::default());
        assert!(listed.complete);
        let [session] = listed.sessions.as_slice() else {
            panic!("{listed:#?}")
        };
        assert_eq!(session.external_id, thread);
        assert_eq!(session.transcripts, vec![canonical]);
        std::fs::remove_dir_all(base).unwrap();
    }

    /// Two equally current shards name the conversation ambiguously; others stand.
    #[test]
    fn equally_current_shards_leave_other_sessions_and_say_incomplete() {
        let home = home();
        let native = "11111111-1111-4111-8111-111111111111";
        let other = "33333333-3333-4333-8333-333333333333";
        let dir = home.join("sessions/2026/09/28");
        let when = ago(60);
        for name in [
            format!("rollout-2026-09-28T10-00-00-{native}.jsonl"),
            format!(
                "rollout-2026-09-28T11-00-00-{native}_22222222-2222-4222-8222-222222222222.jsonl"
            ),
        ] {
            write(
                &dir.join(name),
                &[meta(native, native, "2026-09-28T10:00:00Z", json!({}))],
                when,
            );
        }
        write(
            &dir.join(format!("rollout-2026-09-28T12-00-00-{other}.jsonl")),
            &[meta(other, other, "2026-09-28T12:00:00Z", json!({}))],
            when,
        );
        let listed = Store::new(home.clone()).list(List::default());
        assert!(!listed.complete);
        assert_eq!(
            listed
                .sessions
                .iter()
                .map(|s| s.external_id.as_str())
                .collect::<Vec<_>>(),
            [other]
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Codex files a sub-agent beside its lead; its opening names its lead and its
    /// nickname, and the first thing it was asked is its task. A finished one started
    /// by another sub-agent names that one as its lead.
    #[test]
    fn sub_agents_are_their_lead_s_never_conversations() {
        let home = home();
        let dir = home.join("sessions/2026/09/26");
        let lead = "11111111-1111-4111-8111-111111111111";
        let turing = "22222222-2222-4222-8222-222222222222";
        let nested = "33333333-3333-4333-8333-333333333333";
        write(
            &dir.join(format!("rollout-2026-09-26T10-00-00-{lead}.jsonl")),
            &[meta(lead, lead, "2026-09-26T10:00:00Z", json!({}))],
            ago(600),
        );
        write(
            &dir.join(format!("rollout-2026-09-26T10-01-00-{turing}.jsonl")),
            &[
                meta(
                    turing,
                    lead,
                    "2026-09-26T10:01:00Z",
                    json!({"source": {"subagent": {"thread_spawn":
                {"parent_thread_id": lead, "depth": 1, "agent_nickname": "Turing"}}}}),
                ),
                json!({"timestamp": "2026-09-26T10:01:01Z", "type": "response_item", "payload": {"type": "message",
                "role": "user", "content": [{"type": "input_text", "text": "Survey the web dashboard\nwith pointers"}]}}),
            ],
            ago(300),
        );
        write(
            &dir.join(format!("rollout-2026-09-26T10-02-00-{nested}.jsonl")),
            &[meta(
                nested,
                lead,
                "2026-09-26T10:02:00Z",
                json!({"source": {"subagent": {"thread_spawn":
                {"parent_thread_id": turing, "depth": 2, "agent_nickname": "Noether"}}}}),
            )],
            ago(200),
        );
        let listed = Store::new(home.clone()).list(List::default());
        let [session] = listed.sessions.as_slice() else {
            panic!("{listed:#?}")
        };
        assert_eq!(session.external_id, lead);
        let agents = &session.sub_agents;
        assert_eq!(agents.len(), 2, "{agents:#?}");
        assert_eq!(agents[0].external_id, turing);
        assert_eq!(agents[0].name.as_deref(), Some("Turing"));
        assert_eq!(
            agents[0].lead, None,
            "started by the conversation's own agent"
        );
        assert_eq!(agents[0].task.as_deref(), Some("Survey the web dashboard"));
        assert_eq!(agents[1].external_id, nested);
        assert_eq!(agents[1].lead.as_deref(), Some(turing));
        assert_eq!(listed.excluded.len(), 2);
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A conversation nobody named is titled by what its person first asked, past the
    /// harness's own preamble: by the same driver that listed it before they asked, once
    /// they have, though it keeps what it read of every rollout's opening between calls.
    #[test]
    fn a_conversation_nobody_named_says_what_was_asked_for() {
        let home = home();
        let id = "44444444-4444-4444-8444-444444444444";
        let file = home.join(format!(
            "sessions/2026/09/28/rollout-2026-09-28T10-00-00-{id}.jsonl"
        ));
        let opened = [
            meta(id, id, "2026-09-28T10:00:00Z", json!({})),
            json!({"timestamp": "2026-09-28T10:00:01Z", "type": "response_item", "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "<environment_context>\n<cwd>/w</cwd>\n</environment_context>"}]}}),
        ];
        write(&file, &opened, ago(120));
        let store = Store::new(home.clone());
        let listed = store.list(List::default());
        assert_eq!(listed.sessions[0].title, None, "nothing asked yet");
        let asked = json!({"timestamp": "2026-09-28T10:00:02Z", "type": "response_item", "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Fix the flaky login test"}]}});
        write(
            &file,
            &[opened[0].clone(), opened[1].clone(), asked],
            ago(60),
        );
        let listed = store.list(List::default());
        assert_eq!(
            listed.sessions[0].title.as_deref(),
            Some("Fix the flaky login test")
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A fork reads its parent's history up to where it was taken, then says the fork,
    /// then its own; a compaction in what it took was its parent's. A cursor goes on where
    /// the last read stopped, and a tail reads only the newest records.
    #[test]
    fn a_fork_reads_its_parent_s_history_first_and_a_cursor_goes_on() {
        let home = home();
        let dir = home.join("sessions/2026/10/09");
        let parent = "01a12008-a20f-7be0-9c7e-335310b171a6";
        let fork = "01a12009-72d9-7650-8f6d-7e0af99af9d8";
        let said = |at: &str, text: &str| {
            json!({"timestamp": at, "type": "response_item", "payload":
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}})
        };
        // Codex's `compacted` as it wrote it from 2026-09 on, its history left out.
        let compacted = |at: &str, window: &str, total: u64| {
            json!({"timestamp": at, "type": "compacted", "payload": {"message": "",
                "replacement_history": [], "compaction_response_id": "msg_011CfEqmkBnmXf3CgQfUFzUj",
                "latest_token_usage_record": {"thread_id": parent, "turn_id": "01a0bf31-a654",
                    "response_id": "msg_011CfEqmkBnmXf3CgQfUFzUj",
                    "usage": {"input_tokens": total - 1085, "cached_input_tokens": 13782,
                        "cache_write_input_tokens": 0, "output_tokens": 1085,
                        "reasoning_output_tokens": 148, "total_tokens": total}},
                "window_id": window, "first_window_id": "01a12008-w0", "previous_window_id": "01a12008-w0",
                "window_number": 1}})
        };
        let parent_file = dir.join(format!("rollout-2026-10-09T09-39-59-{parent}.jsonl"));
        let taken = [
            meta(parent, parent, "2026-10-09T09:39:59Z", json!({})),
            said("2026-10-09T09:40:00Z", "first"),
            compacted("2026-10-09T09:40:30Z", "01a12008-w1", 33_052),
        ];
        write(
            &parent_file,
            &[
                taken[0].clone(),
                taken[1].clone(),
                taken[2].clone(),
                said("2026-10-09T09:41:00Z", "after the fork"),
            ],
            ago(30),
        );
        let end: usize = taken.iter().map(|r| r.to_string().len() + 1).sum();
        let fork_file = dir.join(format!("rollout-2026-10-09T09-40-52-{fork}.jsonl"));
        let own = [
            meta(
                fork,
                fork,
                "2026-10-09T09:40:52Z",
                json!({"forked_from_id": parent,
            "history_base": {"thread_id": parent, "end_byte_offset": end}}),
            ),
            said("2026-10-09T09:40:53Z", "again"),
            // As Codex wrote it until 2026-07: no window, no tokens.
            json!({"timestamp": "2026-10-09T09:40:54Z", "type": "compacted",
                "payload": {"message": "", "replacement_history": [],
                    "compaction_response_id": null, "latest_token_usage_record": null}}),
            compacted("2026-10-09T09:40:55Z", "01a12009-w2", 412_647),
        ];
        let unnamed: usize = own[..2].iter().map(|r| r.to_string().len() + 1).sum();
        write(&fork_file, &own, ago(20));
        let store = Store::new(home.clone());
        let listed = store.list(List::default());
        let session = listed
            .sessions
            .iter()
            .find(|s| s.external_id == fork)
            .unwrap();
        assert_eq!(session.parent.as_deref(), Some(parent));
        assert_eq!(session.transcripts, vec![fork_file.clone()]);

        let read = store
            .read(Read {
                external_id: fork.into(),
                sub_agent: None,
                cursor: None,
                tail: None,
            })
            .unwrap();
        assert!(read.whole && !read.more && !read.reset);
        let shape: Vec<String> = read
            .events
            .iter()
            .map(|event| match event {
                Event::Words {
                    voice: Voice::Person,
                    text,
                    ..
                } => text.clone(),
                Event::Fork { parent, .. } => format!("fork {parent}"),
                Event::Compacted {
                    id,
                    by: Compactor::Harness { reason: None },
                    tokens_before,
                    tokens_after: None,
                    ..
                } => format!("compacted {id} {tokens_before:?}"),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "first".to_owned(),
                format!("fork {parent}"),
                "again".to_owned(),
                format!("compacted 1:{unnamed} None"),
                "compacted 01a12009-w2 Some(412647)".to_owned(),
            ]
        );

        let mut more = std::fs::OpenOptions::new()
            .append(true)
            .open(&fork_file)
            .unwrap();
        use std::io::Write as _;
        writeln!(more, "{}", said("2026-10-09T09:42:00Z", "later")).unwrap();
        write!(more, "{{\"partial\":").unwrap();
        let next = store
            .read(Read {
                external_id: fork.into(),
                sub_agent: None,
                cursor: Some(read.cursor.clone()),
                tail: None,
            })
            .unwrap();
        assert!(!next.whole && !next.reset);
        assert!(matches!(next.events.as_slice(), [Event::Words { text, .. }] if text == "later"));
        let again = store
            .read(Read {
                external_id: fork.into(),
                sub_agent: None,
                cursor: Some(next.cursor.clone()),
                tail: None,
            })
            .unwrap();
        assert!(
            again.events.is_empty(),
            "a record still being written waits"
        );

        let tail = store
            .read(Read {
                external_id: fork.into(),
                sub_agent: None,
                cursor: None,
                tail: Some(40),
            })
            .unwrap();
        assert!(!tail.whole);
        assert!(
            tail.events
                .iter()
                .all(|e| !matches!(e, Event::Words { text, .. } if text == "first"))
        );

        // A rollout replaced under the cursor starts again.
        std::fs::remove_file(&fork_file).unwrap();
        write(
            &fork_file,
            &[meta(fork, fork, "2026-10-09T09:40:52Z", json!({}))],
            ago(1),
        );
        let reset = store
            .read(Read {
                external_id: fork.into(),
                sub_agent: None,
                cursor: Some(next.cursor),
                tail: None,
            })
            .unwrap();
        assert!(reset.reset && reset.whole);
        std::fs::remove_dir_all(home).unwrap();
    }
}
