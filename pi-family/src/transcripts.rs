//! A pi-family harness's conversations, from their transcripts:
//! `<root>/sessions/<folder>/<started-at>_<id>.jsonl`, and any folder the harness was told
//! to keep them in instead (`--session-dir`, `PI_CODING_AGENT_SESSION_DIR`, pi's
//! `sessionDir` setting), which the harness's own moments name.
//!
//! A transcript opens, in omp, with a fixed-width `title` record rewritten in place, then
//! the `session` header naming the conversation, its folder and, for a fork, the
//! conversation it came from; then entries, one JSON record per line, appended, each
//! naming its parent ([`crate::tree`]). An omp sub-agent's transcript is filed inside its
//! lead's folder, `<conversation>/<job>.jsonl`, and one a sub-agent started inside that
//! one's: those are the conversation's sub-agents, never conversations of their own.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
#[cfg(test)]
use std::fs::File;
use std::io::{self, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use memchr::memmem;
use serde_json::Value;
use steery_driver_common::follow::Followed;
use steery_driver_common::lines::{BATCH, Line, RECORD, capped};
use steery_driver_common::quiet::{Quiet, Stamp};
use steery_driver_common::tree::{Cursor, Trees};
use steery_sdk::wire::harness::{
    self, Events, Fold, Folded, List, Listed, Locate, Located, Read, Session, SubAgent,
};
use steery_sdk::Error;

use crate::Harness;
use crate::events::{self, Reading, millis, text};
use crate::tree::Entries;

/// How deep sub-agents are filed below their conversation's folder: a sub-agent's, the
/// one it started, and the one that one started (omp 18.4).
const SUB_AGENT_DEPTH: usize = 3;
/// The records the head of a transcript is read from: its `title` and `session`.
const HEAD: usize = 4;
/// The longest head record read.
const HEAD_RECORD: usize = 64 << 10;
/// The longest line of a sub-agent's task said.
const TASK: usize = 100;

/// The harness's conversations here: its agent folder, the folder its environment told it
/// to keep them in, and the folders outside it its moments named, remembered for as long
/// as this driver runs; every transcript the last `sessions/list` filed, by its id; and
/// the trees, titles and sub-agents' starts of the transcripts read.
pub struct Store {
    harness: Harness,
    home: PathBuf,
    root: PathBuf,
    workspaces: Option<PathBuf>,
    /// `PI_CODING_AGENT_SESSION_DIR`, where this driver was started with it.
    chosen: Option<PathBuf>,
    named: Mutex<BTreeSet<PathBuf>>,
    filing: Mutex<Arc<BTreeMap<String, Vec<PathBuf>>>>,
    trees: Trees<Entries>,
    quiet: Quiet,
    titles: Titles,
    starts: Starts,
    jobs: events::Conversations,
    listings: Listings,
    sessions: Sessions,
    duplicates: Duplicates,
}

/// Every transcript filed as a conversation, by the id it is filed under.
struct Filed {
    by_id: BTreeMap<String, Vec<PathBuf>>,
    /// Every folder was read whole.
    complete: bool,
}

fn directories(parent: &Path, complete: &mut bool) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match std::fs::read_dir(parent) {
        Ok(entries) => {
            for entry in entries {
                match entry.and_then(|e| Ok((e.file_type()?, e.path()))) {
                    Ok((kind, path)) if kind.is_dir() => dirs.push(path),
                    Ok(_) => {}
                    Err(_) => *complete = false,
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => *complete = false,
    }
    dirs
}

impl Store {
    pub fn new(harness: Harness, home: &Path, root: PathBuf, chosen: Option<PathBuf>) -> Self {
        Self {
            harness,
            home: home.to_owned(),
            root,
            workspaces: None,
            chosen,
            named: Mutex::new(BTreeSet::new()),
            filing: Mutex::new(Arc::new(BTreeMap::new())),
            trees: Trees::default(),
            quiet: Quiet::default(),
            titles: Titles::default(),
            starts: Starts::default(),
            jobs: events::Conversations::default(),
            listings: Listings::default(),
            sessions: Sessions::default(),
            duplicates: Duplicates::default(),
        }
    }

    pub fn with_workspaces(mut self, config: &Path) -> Self {
        self.workspaces = Some(config.join("session-state"));
        self
    }

    pub fn harness(&self) -> Harness {
        self.harness
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `sessions/list`: every conversation updated since `seen_since`.
    pub fn list(&self, list: List) -> Listed {
        self.remember(&list.transcripts);
        let mut stats = StatCache::default();
        let filed = self.filed(&mut stats);
        let mut complete = filed.complete;
        let mut sessions = Vec::new();
        let resolved: BTreeMap<&str, Option<PathBuf>> = filed
            .by_id
            .iter()
            .map(|(id, files)| {
                (
                    id.as_str(),
                    self.duplicates
                        .resolve(self.harness, id, files, &mut stats),
                )
            })
            .collect();
        self.duplicates.keep_only(&filed.by_id);
        // A read that said nothing is answered again only while its conversation still
        // resolves to the same single transcript it was read from.
        self.quiet.keep(|id, _, at| {
            resolved
                .get(id)
                .and_then(|file| file.as_ref())
                .is_some_and(|file| at.len() == 1 && &at[0] == file)
        });
        for id in filed.by_id.keys() {
            // Unresolved duplicate transcripts name one id ambiguously: neither is read.
            let Some(file) = resolved.get(id.as_str()).and_then(|file| file.as_deref()) else {
                complete = false;
                continue;
            };
            if let Some(session) = self.session(id, file, list.seen_since, &mut stats) {
                sessions.push(session);
            }
        }
        self.sessions.keep_only(filed.by_id.values().flatten());
        // A filing that missed a folder stands for nothing: each lookup reads them all.
        let next_filing = Arc::new(if filed.complete {
            filed.by_id
        } else {
            BTreeMap::new()
        });
        *self.filing.lock().unwrap_or_else(|e| e.into_inner()) = next_filing;
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Listed {
            sessions,
            excluded: Vec::new(),
            complete,
            cursor: None,
            after: None,
            gone: Vec::new(),
        }
    }

    /// `sessions/locate`.
    pub fn locate(&self, locate: Locate) -> Result<Located, Error> {
        let file = self.find(&locate.external_id)?;
        let mut stats = StatCache::default();
        let session = self
            .session(&locate.external_id, &file, None, &mut stats)
            .ok_or_else(|| {
                steery_driver_common::outcome::unclassified(format!("the driver cannot read {}", file.display()))
            })?;
        Ok(Located { session })
    }

    /// `sessions/read`: the events of a conversation, or of one of its sub-agents. The
    /// same read that said nothing, of a transcript that still stands as it did, is
    /// answered again without finding or reading the transcript ([`Quiet`]). Measured
    /// 2026-10-17 on a Mac with 411 omp conversations holding 600,000 records, past the
    /// trees' bound: a sweep's 938 reads took 5.5 s walked, 0.37 s answered so.
    ///
    /// Only the transcript read is stamped; a second transcript filed under the same id is
    /// seen at the next `sessions/list`, which lets go of a read no longer filed once
    /// ([`Quiet::keep`]).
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
        let (lead, reading) = self.reading(&read.external_id, read.sub_agent.as_deref())?;
        let stamp = Stamp::at(&reading.file);
        let events = read_from(
            &self.trees,
            &reading,
            stamp,
            read.cursor.as_deref(),
            read.tail,
        )?;
        // Only a transcript still for `SETTLE` says the same again: before that, a failure
        // held back is decided by time alone.
        if let (Some(cursor), Some(stamp)) = (read.cursor.as_deref(), stamp)
            && still(stamp)
            && events.cursor == cursor
            && events.events.is_empty()
            && !events.more
            && !events.reset
        {
            self.quiet.said_nothing(
                &read.external_id,
                read.sub_agent.as_deref(),
                vec![(reading.file.clone(), stamp)],
                vec![lead],
                cursor,
                events.whole,
            );
        }
        Ok(events)
    }

    /// `sessions/fold`: the events of the records the plugin door carried, folded as
    /// [`Self::read`] folds the same records from the transcript, so either feed gives one
    /// conversation the same events and ids. The door sends every entry in the order the
    /// harness appended it, branches left behind included, so nothing is given apart as
    /// what it spent. A record sent as its id alone is read from the transcript; one the
    /// transcript does not hold yet is left, with those after it, for the next fold, until
    /// the conversation was quiet for [`events::SETTLE`]. Until its transcript is written
    /// (pi writes it at the first message) nothing is folded.
    pub fn fold(&self, fold: Fold) -> Result<Folded, Error> {
        let given = fold.cursor.as_deref().map(parse_cursor).transpose()?;
        let unchanged = || {
            fold.cursor
                .clone()
                .unwrap_or_else(|| fold_cursor(false, ""))
        };
        let reading = match self.reading(&fold.external_id, fold.sub_agent.as_deref()) {
            Ok((_, reading)) => reading,
            Err(Error::Refused(outcome)) if outcome.word == steery_sdk::refusal::Word::Gone => {
                return Ok(Folded {
                    cursor: unchanged(),
                    events: Vec::new(),
                    consumed: 0,
                });
            }
            Err(error) => return Err(error),
        };
        let still = Duration::from_millis(fold.quiet) >= events::SETTLE;
        let mut kept = self.kept(&reading.file, &fold.records)?;
        let mut ids = Vec::with_capacity(fold.records.len());
        let mut records = Vec::with_capacity(fold.records.len());
        for record in fold.records {
            let value = match record.value {
                Some(value) => Some(value),
                None => match kept.remove(&record.id) {
                    Some(value) => value,
                    None if still => None,
                    None => break,
                },
            };
            ids.push(record.id);
            records.push(events::Record { start: 0, value });
        }
        let forked = given.as_ref().is_some_and(Given::forked);
        let end = if still {
            events::End::Still
        } else {
            events::End::Open
        };
        let mut said = events::read(&reading, &records, forked, end);
        // As a read's batch: a fold that held back a whole batch would never move on.
        if said.consumed == 0 && weight(&records) >= BATCH {
            said = events::read(&reading, &records, forked, events::End::Forced);
        }
        let cursor = match said.consumed.checked_sub(1) {
            Some(last) => fold_cursor(said.forked, &ids[last]),
            None => unchanged(),
        };
        Ok(Folded {
            cursor,
            events: said.events,
            consumed: u32::try_from(said.consumed).unwrap_or(u32::MAX),
        })
    }

    /// The transcript's own copies of the `records` the door sent as their ids alone, by
    /// id, where the transcript holds them yet: none where it is over [`RECORD`].
    fn kept(
        &self,
        file: &Path,
        records: &[harness::Record],
    ) -> Result<HashMap<String, Option<Value>>, Error> {
        let wanted: Vec<&str> = records
            .iter()
            .filter(|record| record.value.is_none())
            .map(|record| record.id.as_str())
            .collect();
        if wanted.is_empty() {
            return Ok(HashMap::new());
        }
        self.trees
            .walk(file, Entries::default(), |walk| {
                wanted
                    .into_iter()
                    .filter_map(|id| {
                        let at = walk.named(id)?;
                        Some(
                            walk.record(walk.tree.node(at))
                                .map(|record| (id.to_owned(), record.value)),
                        )
                    })
                    .collect()
            })
            .map_err(steery_driver_common::outcome::unclassified)
    }

    /// The lead's transcript, and what reading the conversation, or one of its sub-agents,
    /// needs: its transcript, and for a fork the conversation it came from.
    fn reading(&self, id: &str, sub_agent: Option<&str>) -> Result<(PathBuf, Reading), Error> {
        let lead = self.find(id)?;
        let file = match sub_agent {
            None => lead.clone(),
            Some(agent) => {
                let mut stats = StatCache::default();
                let found = self
                    .sub_agents(&lead, &mut None, &mut stats)
                    .into_iter()
                    .find(|found| {
                        found.external_id == *agent || found.name.as_deref() == Some(agent)
                    })
                    .ok_or_else(|| {
                        Error::refused(steery_sdk::refusal::Word::Gone, format!("{} has no sub-agent {agent} in {id}", self.harness.id(),))
                    })?;
                found.transcripts.into_iter().next().unwrap_or(lead.clone())
            }
        };
        let head = head(&lead);
        let fork = match sub_agent {
            None => parent(id, &head).zip(head.created_at),
            Some(_) => None,
        };
        let reading = Reading {
            harness: self.harness,
            blobs: events::blobs(&file, &self.root),
            cwd: head.cwd,
            servers: crate::calls::servers(&self.root),
            fork,
            jobs: self.jobs.jobs(&file),
            file,
        };
        Ok((lead, reading))
    }

    /// The one transcript of conversation `id`.
    pub fn find(&self, id: &str) -> Result<PathBuf, Error> {
        let mut files = self.transcripts(id);
        match files.len() {
            0 => Err(Error::refused(steery_sdk::refusal::Word::Gone, format!("{} has no conversation {id} here", self.harness.id()))),
            1 => Ok(files.remove(0)),
            _ => {
                let mut stats = StatCache::default();
                self.duplicates
                    .resolve(self.harness, id, &files, &mut stats)
                    .ok_or_else(|| {
                        steery_driver_common::outcome::unclassified(format!(
                            "more than one {} transcript has the id {id}",
                            self.harness.id()
                        ))
                    })
            }
        }
    }

    /// Every transcript filed under `id`: one, where the harness's store is as it keeps it.
    /// As the last `sessions/list` filed it while each of those files is still there: the
    /// runtime lists before it asks anything of each conversation in a sweep, so a second
    /// transcript under the same id is seen at the next list. Otherwise looked up in each
    /// folder's listing as it stands, never by indexing every file. Measured 2026-10-17 on
    /// a Mac with 413 omp conversations in 107 folders: `held` 1.5–2 ms a call looking in
    /// every folder, almost all of a sweep's 2 s of `held` and `idle`.
    pub fn transcripts(&self, id: &str) -> Vec<PathBuf> {
        if id.is_empty() || id.chars().any(char::is_control) {
            return Vec::new();
        }
        let filing = Arc::clone(&self.filing.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(files) = filing
            .get(id)
            // A link is never read, as no folder's listing takes one.
            .filter(|files| {
                files
                    .iter()
                    .all(|file| std::fs::symlink_metadata(file).is_ok_and(|meta| meta.is_file()))
            })
        {
            return files.clone();
        }
        let (folders, _) = self.folders();
        let mut stats = StatCache::default();
        let mut found = Vec::new();
        for folder in folders {
            if let Some((files, _)) = self.listings.files(&folder, &mut stats) {
                found.extend(files.iter().filter(|path| id_of(path) == Some(id)).cloned());
            }
        }
        found
    }

    /// Keep the folders of transcripts the harness's moments named.
    fn remember(&self, named: &[PathBuf]) {
        let folders = named
            .iter()
            .filter(|file| file.is_absolute() && file.extension().is_some_and(|ext| ext == "jsonl"))
            .filter_map(|file| file.parent())
            .filter_map(|folder| folder.canonicalize().ok());
        self.named
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(folders);
    }

    /// The folders conversations are filed in: each of `<root>/sessions/*`, then the one
    /// `PI_CODING_AGENT_SESSION_DIR` names, in pi the one its `sessionDir` setting names,
    /// and those the harness's moments named, each once, none a sub-agent's.
    fn folders(&self) -> (Vec<PathBuf>, bool) {
        let mut complete = true;
        let raw_sessions = self.root.join("sessions");
        // An isolated turn overlay symlinks `sessions` to its workspace's shared
        // `session-state/<ws>/.{omp,pi}/agent/sessions`. Canonicalize a symlinked root so
        // transcripts keep their lasting path and never duplicate the workspace walk below.
        let sessions = if raw_sessions
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            raw_sessions.canonicalize().unwrap_or(raw_sessions)
        } else {
            raw_sessions
        };
        let mut folders = directories(&sessions, &mut complete);
        let own = sessions.canonicalize().ok();
        // Each of the harness's own folders is a directory (never a link) right in
        // `sessions`, so it resolves to `own/<name>`: a folder named elsewhere whose parent
        // is not `own` is none of them, with no `realpath` of theirs. Resolving each of 107
        // on every call made `held` 20 times slower (0.8 to 16.7 ms) once one folder outside
        // was named, and a sweep's calls kept the driver busy (2026-10-17).
        let mut seen: BTreeSet<PathBuf> = match &own {
            Some(_) => BTreeSet::new(),
            None => folders
                .iter()
                .filter_map(|folder| folder.canonicalize().ok())
                .collect(),
        };
        let chosen = self
            .chosen
            .clone()
            .into_iter()
            .chain(self.setting())
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| dir.canonicalize().ok());
        // A named folder that is gone holds nothing. Kept, it left every filing incomplete,
        // so each `held` and `idle` walked every folder again: 10,241 walks in 32 s, 0.95 of
        // a core (2026-12-24, omp had renamed one folder).
        let named = {
            let mut named = self.named.lock().unwrap_or_else(|e| e.into_inner());
            named.retain(|folder| {
                !matches!(folder.symlink_metadata(), Err(e) if e.kind() == io::ErrorKind::NotFound)
            });
            named.clone()
        };
        let mut managed = Vec::new();
        if let Some(base) = &self.workspaces {
            for workspace in directories(base, &mut complete) {
                if !workspace.file_name().is_some_and(|name| {
                    uuid::Uuid::parse_str(&name.to_string_lossy()).is_ok()
                }) {
                    continue;
                }
                let sessions = self.harness.default_root(&workspace).join("sessions");
                // Never follow a link out of a workspace, including at a parent.
                if sessions.ancestors().take_while(|dir| *dir != workspace)
                    .all(|dir| dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()))
                {
                    for folder in directories(&sessions, &mut complete) {
                        match folder.canonicalize() {
                            Ok(path) => managed.push(path),
                            Err(_) => complete = false,
                        }
                    }
                }
            }
        }
        for folder in chosen.chain(named).chain(managed) {
            let filed_by_harness = own.is_some() && folder.parent() == own.as_deref();
            if filed_by_harness || companion(&folder).is_file() || !seen.insert(folder.clone()) {
                continue;
            }
            folders.push(folder);
        }
        (folders, complete)
    }

    fn filed(&self, stats: &mut StatCache) -> Filed {
        let (folders, mut complete) = self.folders();
        let mut by_id: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for folder in folders {
            let Some((files, whole)) = self.listings.files(&folder, stats) else {
                complete = false;
                continue;
            };
            complete &= whole;
            for path in files.iter() {
                if let Some(id) = id_of(path) {
                    by_id.entry(id.to_owned()).or_default().push(path.clone());
                }
            }
        }
        Filed { by_id, complete }
    }

    /// pi's `sessionDir` in its `settings.json`, `~` read as the person's home.
    fn setting(&self) -> Option<PathBuf> {
        if self.harness != Harness::Pi {
            return None;
        }
        let bytes = std::fs::read(self.root.join("settings.json")).ok()?;
        let bytes = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
        let settings: Value = serde_json::from_slice(bytes).ok()?;
        let dir = text(&settings, "sessionDir")?.trim();
        Some(match dir.strip_prefix('~') {
            Some("") => self.home.clone(),
            Some(rest) => self.home.join(rest.strip_prefix('/')?),
            None => PathBuf::from(dir),
        })
    }

    /// A conversation as `sessions/list` says it, where it changed at or after `since`:
    /// one that did not is never read. One whose files and folders all stand as they did
    /// when it was last said is said again as it was ([`Sessions`]).
    fn session(
        &self,
        id: &str,
        file: &Path,
        since: Option<u64>,
        stats: &mut StatCache,
    ) -> Option<Session> {
        let file_mark = stats.mark(file)?;
        let updated_at =
            millis_of(file_mark.changed).filter(|at| since.is_none_or(|since| *at >= since))?;
        if let Some(session) = self.sessions.again(file, Some(file_mark), stats) {
            return Some(session);
        }
        let mut read = Some(Marks {
            present: vec![(file.to_owned(), file_mark)],
            absent: Vec::new(),
        });
        let head = head(file);
        let parent = parent(id, &head);
        let title = match self.harness {
            Harness::Omp => head.title,
            Harness::Pi => self.titles.title(file, updated_at),
        };
        let session = Session {
            external_id: id.to_owned(),
            parent,
            title,
            cwd: head.cwd,
            created_at: head.created_at,
            updated_at,
            transcripts: vec![file.to_owned()],
            app: false,
            sub_agents: self.sub_agents(file, &mut read, stats),
        };
        self.sessions.keep(file, &session, read);
        Some(session)
    }
}

/// Memoized `Mark::at` lookups for the duration of one `sessions/list` call, so shared
/// project folders and sub-agent directories are `stat`ed at most once per sweep.
#[derive(Default)]
struct StatCache(HashMap<PathBuf, Option<Mark>>);

impl StatCache {
    fn mark(&mut self, path: &Path) -> Option<Mark> {
        if let Some(&cached) = self.0.get(path) {
            return cached;
        }
        let mark = Mark::at(path);
        self.0.insert(path.to_owned(), mark);
        mark
    }

    fn remember(&mut self, path: &Path, mark: Option<Mark>) {
        self.0.insert(path.to_owned(), mark);
    }
}

/// Each conversation as the last `sessions/list` said it, by its transcript, with what it
/// was read from ([`ReadFrom`]): said again as it was while each of those stands as it did, so
/// a listing of nothing new opens no transcript. Measured 2026-11-07 on aram-work-mac (omp:
/// 199 conversations of the last 3 days, 2,363 sub-agents, asked every 4–6 s): 71 % of the
/// omp driver's CPU was `sessions/list` opening each transcript's head and its sub-agents'
/// starts again on every call.
#[derive(Default)]
struct Sessions {
    kept: Mutex<HashMap<PathBuf, (Session, Marks)>>,
}

/// What a cached conversation depends on:
/// - `present`: deduplicated files and sub-agent folders that existed when read.
/// - `absent`: sub-agent folders that did not exist when read, paired with their parent
///   folder's [`Mark`] as a fast-path so sibling sessions changing the parent never evict
///   unrelated cached conversations.
struct Marks {
    present: Vec<(PathBuf, Mark)>,
    absent: Vec<AbsentDir>,
}

struct AbsentDir {
    folder: PathBuf,
    parent: PathBuf,
    parent_mark: Mark,
}

/// What a listing of one conversation was read from ([`Marks`]); `None` where something
/// read cannot be vouched for by a mark: it is read again at the next listing.
type ReadFrom = Option<Marks>;

/// A file or folder as `stat` says it: another where any of this changed. A folder's
/// changes when an entry is added to it, removed from it or renamed in it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Mark {
    dev: u64,
    ino: u64,
    len: u64,
    changed: SystemTime,
}

impl Mark {
    fn of(meta: &std::fs::Metadata) -> Option<Self> {
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            changed: meta.modified().ok()?,
        })
    }

    fn at(path: &Path) -> Option<Self> {
        Self::of(&std::fs::metadata(path).ok()?)
    }
}

/// `path`, as `mark` says it stood, among what `read` was read from; where it cannot be
/// marked, nothing vouches for the read. Duplicate paths are skipped so a conversation with
/// many sub-agents never `stat`s the same folder repeatedly.
fn depend(read: &mut ReadFrom, path: &Path, mark: Option<Mark>) {
    match (read.as_mut(), mark) {
        (Some(marks), Some(mark)) => {
            if !marks.present.iter().any(|(kept, _)| kept == path) {
                marks.present.push((path.to_owned(), mark));
            }
        }
        _ => *read = None,
    }
}

/// A sub-agent `folder` that did not exist when read, with its `parent`'s current mark.
/// Skipped when `parent` is already tracked in `present`, because any new child directory
/// inside `parent` moves `parent`'s mark and invalidates the conversation directly.
fn depend_absent(read: &mut ReadFrom, folder: &Path, parent: &Path, parent_mark: Option<Mark>) {
    match (read.as_mut(), parent_mark) {
        (Some(marks), Some(parent_mark)) => {
            if marks.present.iter().any(|(kept, _)| kept == parent) {
                return;
            }
            if !marks.absent.iter().any(|kept| kept.folder == folder) {
                marks.absent.push(AbsentDir {
                    folder: folder.to_owned(),
                    parent: parent.to_owned(),
                    parent_mark,
                });
            }
        }
        _ => *read = None,
    }
}

impl Sessions {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, (Session, Marks)>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The conversation of `file` as it was last said, where everything it was read from
    /// stands as it did.
    fn again(
        &self,
        file: &Path,
        file_mark: Option<Mark>,
        stats: &mut StatCache,
    ) -> Option<Session> {
        let mut kept = self.lock();
        let (session, read) = kept.get_mut(file)?;
        for (path, mark) in &read.present {
            let current = if path == file {
                file_mark
            } else {
                stats.mark(path)
            };
            if current != Some(*mark) {
                return None;
            }
        }
        for absent in &mut read.absent {
            let parent_now = stats.mark(&absent.parent)?;
            if parent_now == absent.parent_mark {
                continue;
            }
            if stats.mark(&absent.folder).is_some() {
                return None;
            }
            if parent_now.changed.elapsed().is_ok_and(|age| age >= SETTLED) {
                absent.parent_mark = parent_now;
            }
        }
        Some(session.clone())
    }

    /// Keep `session` as `file`'s, where what it was read from can vouch for it: every
    /// mark older than [`SETTLED`], as a stamp as coarse as a second could hide a change
    /// made in the tick it was read in.
    fn keep(&self, file: &Path, session: &Session, read: ReadFrom) {
        let settled = |mark: &Mark| mark.changed.elapsed().is_ok_and(|age| age >= SETTLED);
        let mut kept = self.lock();
        match read.filter(|read| {
            read.present.iter().all(|(_, mark)| settled(mark))
                && read.absent.iter().all(|a| settled(&a.parent_mark))
        }) {
            Some(read) => kept.insert(file.to_owned(), (session.clone(), read)),
            None => kept.remove(file),
        };
    }

    /// Forget every conversation but those of `filed`, the transcripts a listing filed.
    fn keep_only<'a>(&self, filed: impl Iterator<Item = &'a PathBuf>) {
        let filed: HashSet<&PathBuf> = filed.collect();
        self.lock().retain(|file, _| filed.contains(file));
    }
}

/// pi's titles, by transcript, as they stood when the file last changed. pi keeps no
/// title at the head of its file: the newest `session_info` name holds, and one with no
/// name clears it, after which pi shows its person's opening words again.
#[derive(Default)]
struct Titles {
    kept: Mutex<BTreeMap<PathBuf, (u64, Option<String>)>>,
}

impl Titles {
    fn title(&self, file: &Path, changed: u64) -> Option<String> {
        if let Some((at, title)) = self
            .kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(file)
            && *at == changed
        {
            return title.clone();
        }
        let title = pi_title(file);
        self.kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(file.to_owned(), (changed, title.clone()));
        title
    }
}

/// pi's title for a transcript: its newest `session_info` name, else what its person
/// asked for first.
fn pi_title(file: &Path) -> Option<String> {
    let mut reader = BufReader::new(steery_driver_common::confine::open_regular_ro(file).ok()?);
    let mut line = Vec::with_capacity(4096);
    let (mut named, mut asked) = (None, None);
    loop {
        match capped(&mut reader, &mut line, HEAD_RECORD) {
            Ok(Line::Whole) => {}
            Ok(Line::Long) => continue,
            Ok(Line::Partial) | Err(_) => break,
        }
        if line.starts_with(br#"{"type":"session_info""#)
            && let Ok(record) = serde_json::from_slice::<Value>(&line)
        {
            named = text(&record, "name").and_then(clean);
        } else if asked.is_none()
            && line.starts_with(br#"{"type":"message""#)
            && let Ok(record) = serde_json::from_slice::<Value>(&line)
            && let Some(message) = record.get("message")
            && text(message, "role") == Some("user")
        {
            asked = asked_for(message.get("content"));
        }
    }
    named.or(asked)
}

/// What a person asked for, as a title: the first line of their words that is no markup,
/// at most 72 characters of whole words, after `## My request:` where a harness wrapped
/// it; none where the words open with a preamble a harness put there.
fn asked_for(content: Option<&Value>) -> Option<String> {
    const MARKER: &str = "## My request:";
    const PREAMBLE: [&str; 4] = [
        "# AGENTS.md",
        "<environment_context>",
        "# Files mentioned",
        "<user_instructions>",
    ];
    const MOST: usize = 72;
    let whole = match content? {
        Value::String(said) => said.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| text(part, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let asked = match whole.split_once(MARKER) {
        Some((_, asked)) => asked,
        None if PREAMBLE
            .iter()
            .any(|start| whole.trim_start().starts_with(start)) =>
        {
            return None;
        }
        None => &whole,
    };
    first_line(asked, MOST)
}

/// The first line of `said` that is no markup, as at most `most` characters of whole
/// words.
fn first_line(said: &str, most: usize) -> Option<String> {
    let first = said
        .lines()
        .map(str::trim)
        .find(|line| {
            line.len() > 2
                && !line.starts_with('<')
                && !line.starts_with('#')
                && !line.starts_with("```")
        })?
        .trim_start_matches(['-', '*', '>', ' '])
        .trim();
    let mut line = String::new();
    for word in first.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > most {
            line.push('…');
            break;
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    clean(&line)
}

/// The transcript a folder is the companion of: `<folder>.jsonl` beside it. A folder with
/// one holds that transcript's sub-agents.
fn companion(folder: &Path) -> PathBuf {
    let mut file = folder.as_os_str().to_owned();
    file.push(".jsonl");
    PathBuf::from(file)
}

/// The id a transcript is filed under: all that follows the first `_` of its name. The
/// stamp before it holds none, and an id may.
pub fn id_of(file: &Path) -> Option<&str> {
    Some(file.file_stem()?.to_str()?.split_once('_')?.1)
        .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
}

/// The conversation a fork came from, as its header names it: by its id, or by its
/// transcript.
fn parent(id: &str, head: &Head) -> Option<String> {
    let named = head.parent.as_deref()?;
    let parent = if named.contains('/') {
        id_of(Path::new(named))?
    } else {
        named
    };
    (!parent.is_empty() && parent != id).then(|| parent.to_owned())
}

impl Store {
    /// The sub-agents filed in a conversation's folder, and in theirs: each a transcript
    /// whose header names who started it (`parentSession`), named for its job, with the
    /// `task` call that started it and what that call asked of it. `read` gets each file and
    /// folder they were read from.
    fn sub_agents(&self, file: &Path, read: &mut ReadFrom, stats: &mut StatCache) -> Vec<SubAgent> {
        let mut found = Vec::new();
        self.visit(file, None, 1, &mut found, read, stats);
        found.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.external_id.cmp(&b.external_id))
        });
        found
    }

    /// The sub-agents `starter` started, filed in the folder named for its transcript, and
    /// those they started in turn, `lead` being the sub-agent `starter` is. `read` gets each
    /// file and folder read: the folder, or where there is none an [`AbsentDir`] guarded by
    /// the folder it would be made in; each file whose head names no starter yet, which
    /// writing it changes; and `starter`, whose `task` calls name what each started.
    fn visit(
        &self,
        starter: &Path,
        lead: Option<&str>,
        depth: usize,
        out: &mut Vec<SubAgent>,
        read: &mut ReadFrom,
        stats: &mut StatCache,
    ) {
        let folder = starter.with_extension("");
        match std::fs::metadata(&folder) {
            Ok(meta) => {
                let mark = Mark::of(&meta);
                stats.remember(&folder, mark);
                depend(read, &folder, mark);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                stats.remember(&folder, None);
                match folder.parent() {
                    Some(up) => depend_absent(read, &folder, up, stats.mark(up)),
                    None => *read = None,
                }
                return;
            }
            Err(_) => {
                *read = None;
                return;
            }
        }
        let Some((files, whole)) = self.listings.files(&folder, stats) else {
            *read = None;
            return;
        };
        if !whole {
            *read = None;
        }
        let mut filed: Vec<(&PathBuf, String, Arc<SubHead>)> = Vec::new();
        for path in files.iter() {
            let Some(job) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            match self.listings.head(&folder, path) {
                Some(head) => filed.push((path, job.to_owned(), head)),
                None => depend(read, path, stats.mark(path)),
            }
        }
        if filed.is_empty() {
            return;
        }
        depend(read, starter, stats.mark(starter));
        let jobs = self
            .starts
            .jobs(starter, filed.iter().map(|(_, job, _)| job.as_str()));
        for ((path, job, head), started) in filed.into_iter().zip(jobs) {
            let external_id = head.id.clone().unwrap_or_else(|| job.clone());
            let (started_by, task) =
                started.map_or((None, None), |started| (Some(started.call), started.task));
            out.push(SubAgent {
                external_id: external_id.clone(),
                lead: lead.map(str::to_owned),
                name: Some(job),
                task,
                started_at: head.created_at,
                started_by,
                transcripts: vec![path.clone()],
            });
            if depth < SUB_AGENT_DEPTH {
                self.visit(path, Some(&external_id), depth + 1, out, read, stats);
            }
        }
    }
}

/// How old a folder's change stamp must be before what was read of it is kept: a stamp
/// as coarse as a whole second (HFS+, some network folders) could hide a file added in
/// the tick it was listed in.
const SETTLED: Duration = Duration::from_secs(2);

/// The transcripts in each folder read, as they stood when it last changed, and the heads
/// of its sub-agents' transcripts: a folder is listed again, and its heads read again, only
/// once its own change stamp moved - a transcript added, removed, renamed or made anew in
/// it - and never while that stamp is younger than [`SETTLED`]. A transcript's `session`
/// record is written once, where it starts. Every `sessions/read` finds its conversation
/// among all of them, and a sub-agent's among its siblings: measured 2026-10-10 on a Mac
/// with 104 omp folders, 2,798 transcripts and 755 sub-agents read every sweep, that
/// listing and those heads made each read 12 ms and the runtime's sweep wait 8-16 s.
#[derive(Default)]
struct Listings {
    kept: Mutex<HashMap<PathBuf, Listing>>,
}

struct Listing {
    changed: SystemTime,
    files: Arc<[PathBuf]>,
    /// Each sub-agent's head read from its file, by the file.
    heads: HashMap<PathBuf, Arc<SubHead>>,
}

/// What a sub-agent's `session` record says of it.
struct SubHead {
    id: Option<String>,
    created_at: Option<u64>,
}

impl Listings {
    /// The `.jsonl` files in `folder`, never a link, and whether every entry was read;
    /// `None` where it cannot be read.
    fn files(&self, folder: &Path, stats: &mut StatCache) -> Option<(Arc<[PathBuf]>, bool)> {
        // Stamped before it is read: a change while it is read moves the stamp past this.
        let changed = stats.mark(folder)?.changed;
        if let Some(listing) = self.lock().get(folder)
            && listing.changed == changed
        {
            return Some((listing.files.clone(), true));
        }
        let mut whole = true;
        let mut files = Vec::new();
        for entry in std::fs::read_dir(folder).ok()? {
            let Ok(entry) = entry else {
                whole = false;
                continue;
            };
            let path = entry.path();
            // A link is never read: it could name a file anywhere.
            if entry.file_type().is_ok_and(|kind| kind.is_file())
                && path.extension().is_some_and(|ext| ext == "jsonl")
            {
                files.push(path);
            }
        }
        let files: Arc<[PathBuf]> = files.into();
        let mut kept = self.lock();
        if whole && changed.elapsed().is_ok_and(|age| age >= SETTLED) {
            let listing = Listing {
                changed,
                files: files.clone(),
                heads: HashMap::new(),
            };
            kept.insert(folder.to_owned(), listing);
        } else {
            kept.remove(folder);
        }
        Some((files, whole))
    }

    /// The head of `file` in `folder`, where it is a sub-agent's: its header names who
    /// started it (`parentSession`).
    fn head(&self, folder: &Path, file: &Path) -> Option<Arc<SubHead>> {
        if let Some(head) = self
            .lock()
            .get(folder)
            .and_then(|listing| listing.heads.get(file))
        {
            return Some(head.clone());
        }
        let read = head(file);
        read.parent.as_ref()?;
        let found = Arc::new(SubHead {
            id: read.id,
            created_at: read.created_at,
        });
        if let Some(listing) = self.lock().get_mut(folder) {
            listing.heads.insert(file.to_owned(), found.clone());
        }
        Some(found)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Listing>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// What the `task` calls of each transcript started, read on from where the last read left
/// the file, which omp only appends to.
#[derive(Default)]
struct Starts {
    kept: Mutex<HashMap<PathBuf, Started>>,
}

/// The call that started a sub-agent, and the first line of what it asked of it.
#[derive(Clone)]
struct Start {
    call: String,
    task: Option<String>,
}

/// What one transcript's `task` calls started, as far as it has been read.
#[derive(Default)]
struct Started {
    /// How far it was read: a file written whole again is read again from its start.
    followed: Followed,
    /// By job, as omp's result names each sub-agent it filed (`details.progress[].id`).
    jobs: BTreeMap<String, Start>,
    /// The tasks of a call whose result is not written yet, by the call: each task's name,
    /// which its job is, or ends with after a `.`.
    asked: BTreeMap<String, Vec<(String, Start)>>,
}

impl Starts {
    /// What started each of `jobs`, filed for `starter`.
    fn jobs<'a>(&self, starter: &Path, jobs: impl Iterator<Item = &'a str>) -> Vec<Option<Start>> {
        let mut kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        let started = kept.entry(starter.to_owned()).or_default();
        if started.read_on(starter).is_err() {
            *started = Started::default();
        }
        jobs.map(|job| started.job(job).cloned()).collect()
    }
}

impl Started {
    fn job(&self, job: &str) -> Option<&Start> {
        self.jobs.get(job).or_else(|| {
            self.asked
                .values()
                .flatten()
                .find(|(name, _)| {
                    job.strip_suffix(name.as_str())
                        .is_some_and(|before| before.is_empty() || before.ends_with('.'))
                })
                .map(|(_, start)| start)
        })
    }

    fn read_on(&mut self, file: &Path) -> io::Result<()> {
        let open = steery_driver_common::confine::open_regular_ro(file)?;
        if self.followed.restart(&open)? {
            self.jobs.clear();
            self.asked.clear();
        }
        let mut messages = Vec::new();
        self.followed.read_on(&open, |line, _, _| {
            if line.len() <= RECORD
                && memmem::find(line, b"\"task\"").is_some()
                && let Ok(mut record) = serde_json::from_slice::<Value>(line)
                && text(&record, "type") == Some("message")
                && let Some(message) = record.get_mut("message")
            {
                messages.push(message.take());
            }
            true
        })?;
        for message in &messages {
            self.record(message);
        }
        Ok(())
    }

    /// A `task` call, each of its tasks named; and its result, naming the job each task
    /// was filed as, by the task's place in the call.
    fn record(&mut self, message: &Value) {
        let task = |said: Option<&str>| said.and_then(|said| first_line(said, TASK));
        match text(message, "role") {
            Some("assistant") => {
                let calls = message
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(|block| {
                        text(block, "type") == Some("toolCall")
                            && text(block, "name") == Some("task")
                    });
                for block in calls {
                    let Some(call) = text(block, "id") else {
                        continue;
                    };
                    let tasks = block
                        .pointer("/arguments/tasks")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|asked| {
                            let name = text(asked, "name").filter(|name| !name.is_empty())?;
                            Some((
                                name.to_owned(),
                                Start {
                                    call: call.to_owned(),
                                    task: task(text(asked, "task")),
                                },
                            ))
                        })
                        .collect();
                    self.asked.insert(call.to_owned(), tasks);
                }
            }
            Some("toolResult") if text(message, "toolName") == Some("task") => {
                let Some(call) = text(message, "toolCallId") else {
                    return;
                };
                let filed: Vec<&Value> = message
                    .pointer("/details/progress")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .collect();
                if filed.is_empty() {
                    return;
                }
                let asked = self.asked.remove(call).unwrap_or_default();
                for job in filed {
                    let Some(id) = text(job, "id").filter(|id| !id.is_empty()) else {
                        continue;
                    };
                    let said = job
                        .get("index")
                        .and_then(Value::as_u64)
                        .and_then(|at| asked.get(usize::try_from(at).ok()?))
                        .and_then(|(_, start)| start.task.clone());
                    self.jobs.insert(
                        id.to_owned(),
                        Start {
                            call: call.to_owned(),
                            task: task(text(job, "assignment")).or(said),
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

/// What the head of a transcript records about its conversation.
#[derive(Default)]
pub struct Head {
    pub id: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
    pub created_at: Option<u64>,
    /// The `parentSession` its header names: an id, or a transcript's path.
    pub parent: Option<String>,
}

/// The title omp keeps current, else the one the conversation started with, and what the
/// `session` header says.
pub fn head(file: &Path) -> Head {
    let mut found = Head::default();
    let Ok(open) = steery_driver_common::confine::open_regular_ro(file) else {
        return found;
    };
    let mut reader = BufReader::new(open);
    let mut line = Vec::new();
    let mut started = None;
    for _ in 0..HEAD {
        match capped(&mut reader, &mut line, HEAD_RECORD) {
            Ok(Line::Whole) => {}
            Ok(Line::Long) => continue,
            Ok(Line::Partial) | Err(_) => break,
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        match text(&record, "type") {
            Some("title") if found.title.is_none() => {
                found.title = text(&record, "title").and_then(clean);
            }
            Some("session") => {
                found.id = text(&record, "id")
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned);
                started = text(&record, "title").and_then(clean);
                found.cwd = text(&record, "cwd")
                    .map(PathBuf::from)
                    .filter(|cwd| cwd.is_absolute());
                found.created_at = text(&record, "timestamp").and_then(millis);
                found.parent = text(&record, "parentSession")
                    .filter(|parent| !parent.is_empty())
                    .map(str::to_owned);
                break;
            }
            _ => {}
        }
    }
    found.title = found.title.or(started);
    found
}

/// A file's change time, in milliseconds since 1970.
fn millis_of(at: SystemTime) -> Option<u64> {
    steery_driver_common::time::system_ms(at)
}

/// A title as a person reads it: trimmed, and only where it is one short line. A harness
/// that wrote something else wrote something no person is shown, so it is dropped rather
/// than repaired.
fn clean(title: &str) -> Option<String> {
    let title = title.trim();
    (!title.is_empty() && !title.chars().any(char::is_control) && title.chars().count() <= 120)
        .then(|| title.to_owned())
}

/// What a read cursor's `mark` keeps: whether the fork was said. Its cursors are
/// `3.<device>.<inode>.<tip>.<at>.<aside>.<forked>` (`steery_driver_common::tree::Cursor`).
const CURSOR: &str = "3";

/// A fold's cursors are `f.<forked>.<id>`: after the entry named `id`, every entry before
/// it in the order the harness appended them folded; `f.0.` before the first.
const FOLD: &str = "f";

/// A cursor this driver gave: a read's, or a fold's.
enum Given {
    Read(Cursor),
    Fold { forked: bool, id: Option<String> },
}

impl Given {
    /// Whether the fork was said before it.
    fn forked(&self) -> bool {
        match self {
            Self::Read(cursor) => cursor.mark == 1,
            Self::Fold { forked, .. } => *forked,
        }
    }
}

fn fold_cursor(forked: bool, id: &str) -> String {
    format!("{FOLD}.{}.{id}", u8::from(forked))
}

fn parse_cursor(cursor: &str) -> Result<Given, Error> {
    let fold = cursor
        .strip_prefix(FOLD)
        .and_then(|rest| rest.strip_prefix('.'))
        .and_then(|rest| rest.split_once('.'))
        .and_then(|(forked, id)| {
            let forked = match forked {
                "0" => false,
                "1" => true,
                _ => return None,
            };
            let id = (!id.is_empty()).then(|| id.to_owned());
            Some(Given::Fold { forked, id })
        });
    fold.or_else(|| {
        Cursor::parse(CURSOR, cursor)
            .filter(|cursor| cursor.mark <= 1)
            .map(Given::Read)
    })
    .ok_or_else(|| Error::invalid(format!("this driver did not give the cursor `{cursor}`")))
}

/// The events of a transcript's active path after `cursor`, or of its entries within
/// `tail` bytes of its end (`Walk::read`). What a branch left behind spent is still
/// spent: once the path is read to its end, every entry off it written since the last
/// read is given as its `tokens` alone, each response once.
///
/// A fold's cursor goes on after its entry where that is on the path, every entry before
/// it in the file read; where it is off the path, the read starts again; where the file
/// does not hold it yet, nothing is read.
fn read_from(
    trees: &Trees<Entries>,
    reading: &Reading,
    stamp: Option<Stamp>,
    cursor: Option<&str>,
    tail: Option<u64>,
) -> Result<Events, Error> {
    let given = cursor.map(parse_cursor).transpose()?;
    let still = stamp.is_some_and(still);
    trees
        .walk(&reading.file, Entries::default(), |walk| {
            let path = walk.tree.path()?;
            let given = match given {
                None | Some(Given::Fold { id: None, .. }) => None,
                Some(Given::Read(cursor)) => Some(cursor),
                Some(Given::Fold {
                    forked,
                    id: Some(id),
                }) => {
                    let Some(at) = walk.named(&id) else {
                        return Ok(Events {
                            cursor: fold_cursor(forked, &id),
                            events: Vec::new(),
                            more: false,
                            reset: false,
                            whole: false,
                            after: None,
                        });
                    };
                    let node = walk.tree.node(at);
                    Some(Cursor {
                        file: walk.file,
                        tip: at + 1,
                        at: node.start,
                        aside: node.end + 1,
                        mark: u64::from(forked),
                    })
                }
            };
            let read = walk.read(&path, given.as_ref(), tail)?;
            let records = &read.records;
            // Where a tail begins inside a fork's copy of its parent, the fork is still to
            // come.
            let forked = match read.mark {
                Some(mark) => mark == 1,
                None if read.from == 0 => false,
                None => reading.fork.as_ref().is_none_or(|(_, began)| {
                    records
                        .iter()
                        .filter_map(|record| record.value.as_ref())
                        .find_map(|record| text(record, "timestamp").and_then(millis))
                        .is_none_or(|at| at >= *began)
                }),
            };
            let end = if read.rest || !still {
                events::End::Open
            } else {
                events::End::Still
            };
            let mut said = events::read(reading, records, forked, end);
            // A batch that held back everything it read would never move on: what it held
            // stands.
            if read.rest && said.consumed == 0 {
                said = events::read(reading, records, forked, events::End::Forced);
            }
            for record in &read.aside {
                if let Some(value) = &record.value {
                    said.events.extend(events::spent(reading, value));
                }
            }
            let consumed = read.from + said.consumed;
            Ok(Events {
                cursor: walk
                    .cursor(&path, consumed, read.through, u64::from(said.forked))
                    .said(CURSOR),
                events: said.events,
                more: read.more,
                reset: read.reset,
                whole: read.from == 0,
                after: tail
                    .is_none()
                    .then(|| walk.after(&path, consumed, read.through))
                    .flatten()
                    .map(str::to_owned),
            })
        })
        .map_err(steery_driver_common::outcome::unclassified)
}

/// How many bytes of JSON `records` hold.
fn weight(records: &[events::Record]) -> u64 {
    records
        .iter()
        .filter_map(|record| record.value.as_ref())
        .map(|value| serde_json::to_vec(value).map_or(0, |bytes| bytes.len() as u64))
        .sum()
}

/// Whether the transcript stamped `stamp` stood still for [`events::SETTLE`].
fn still(stamp: Stamp) -> bool {
    SystemTime::now()
        .duration_since(stamp.modified())
        .is_ok_and(|still| still >= events::SETTLE)
}

#[cfg(test)]
thread_local! {
    static RECORD_IDS_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn record_ids(file: &Path) -> Option<HashSet<String>> {
    #[cfg(test)]
    RECORD_IDS_SCANS.with(|count| count.set(count.get() + 1));
    let bytes = steery_driver_common::confine::read_regular_bytes(file, None).ok()?;
    Some(
        bytes
            .split(|b| *b == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .filter_map(|record| text(&record, "id").map(str::to_owned))
            .collect(),
    )
}

/// Cached duplicate-transcript resolution by conversation id, keyed by the sorted
/// `(path, Mark)` stamps of the candidate files so repeated `sessions/list` witness polls
/// and `find` lookups never re-read or re-parse unchanged split transcripts.
#[derive(Default)]
struct Duplicates {
    kept: Mutex<HashMap<String, (Vec<(PathBuf, Mark)>, Option<PathBuf>)>>,
}

impl Duplicates {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Vec<(PathBuf, Mark)>, Option<PathBuf>)>> {
        self.kept.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn resolve(
        &self,
        harness: Harness,
        id: &str,
        files: &[PathBuf],
        stats: &mut StatCache,
    ) -> Option<PathBuf> {
        match files {
            [] => return None,
            [file] => return Some(file.clone()),
            _ => {}
        }
        let mut stamps: Vec<(PathBuf, Mark)> = files
            .iter()
            .map(|file| stats.mark(file).map(|mark| (file.clone(), mark)))
            .collect::<Option<_>>()?;
        stamps.sort_by(|(left, _), (right, _)| left.cmp(right));
        if let Some((kept_stamps, winner)) = self.lock().get(id)
            && *kept_stamps == stamps
        {
            return winner.clone();
        }
        let winner = resolve_duplicate(harness, &stamps);
        self.lock().insert(id.to_owned(), (stamps, winner.clone()));
        winner
    }

    fn keep_only(&self, by_id: &BTreeMap<String, Vec<PathBuf>>) {
        self.lock()
            .retain(|id, _| by_id.get(id).is_some_and(|files| files.len() > 1));
    }
}

/// Of transcripts filed under one id, the index of the unique file that holds every record
/// of each other file and strictly more records than each other file. omp writes a whole
/// transcript again when a file it holds open is renamed away, so the rewrite holds every
/// record of the renamed copy and more. None when no file strictly holds all others.
fn fullest_index(sets: &[HashSet<String>]) -> Option<usize> {
    (0..sets.len()).find(|&i| {
        sets.iter()
            .enumerate()
            .all(|(j, other)| i == j || (other.is_subset(&sets[i]) && other.len() < sets[i].len()))
    })
}

#[cfg(test)]
fn fullest(files: &[PathBuf]) -> Option<&PathBuf> {
    let sets: Vec<HashSet<String>> = files.iter().map(|f| record_ids(f)).collect::<Option<_>>()?;
    Some(&files[fullest_index(&sets)?])
}

/// Resolve duplicate transcripts filed under one conversation id in a single `record_ids`
/// pass, reusing `Mark` metadata from `StatCache`.
///
/// 1. If one file strictly contains every record id of every other file (`fullest_index`),
///    choose it.
/// 2. For `omp`, if every file sits under two cwd-folder encodings of the same `cwd` inside the
///    same `sessions/` root and shares the same `session` header (`cwd` and `created_at`), they
///    are provably split copies of one conversation (e.g. `-Projects` vs `--Users-aram-Projects--`).
///    Even if the stale copy picked up a stray record or diverged on compaction, choose the copy
///    with the most records (tie-broken by byte size, modified time, projected `--...--` folder,
///    and path).
fn resolve_duplicate(harness: Harness, stamps: &[(PathBuf, Mark)]) -> Option<PathBuf> {
    let sets: Vec<HashSet<String>> = stamps
        .iter()
        .map(|(file, _)| record_ids(file))
        .collect::<Option<_>>()?;
    if let Some(at) = fullest_index(&sets) {
        return Some(stamps[at].0.clone());
    }
    if harness != Harness::Omp || !is_omp_cwd_alias_split(stamps) {
        return None;
    }
    stamps
        .iter()
        .enumerate()
        .max_by(|(i, (left, left_mark)), (j, (right, right_mark))| {
            let left_abs = is_legacy_abs_folder(left);
            let right_abs = is_legacy_abs_folder(right);
            sets[*i]
                .len()
                .cmp(&sets[*j].len())
                .then_with(|| left_mark.len.cmp(&right_mark.len))
                .then_with(|| left_mark.changed.cmp(&right_mark.changed))
                .then_with(|| left_abs.cmp(&right_abs))
                .then_with(|| left.cmp(right))
        })
        .map(|(_, (file, _))| file.clone())
}

fn is_legacy_abs_folder(file: &Path) -> bool {
    file.parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("--") && name.ends_with("--"))
}

fn encode_cwd_segments(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .replace(['/', '\\', ':'], "-")
        .trim_matches('-')
        .to_owned()
}

fn is_omp_cwd_folder_alias(folder: &str, cwd: &Path) -> bool {
    let encoded = encode_cwd_segments(cwd);
    if encoded.is_empty() {
        return folder == "--" || folder == "-";
    }
    if let Some(inner) = folder.strip_prefix("--").and_then(|s| s.strip_suffix("--")) {
        return inner == encoded;
    }
    if let Some(rel) = folder.strip_prefix('-')
        && !rel.starts_with('-')
    {
        return rel.is_empty() || rel == encoded || encoded.ends_with(&format!("-{rel}"));
    }
    false
}

/// Whether `files` are split copies of one `omp` conversation across cwd-folder encodings
/// (such as `-Projects` and `--Users-aram-Projects--`) inside the same `sessions/` root.
fn is_omp_cwd_alias_split(stamps: &[(PathBuf, Mark)]) -> bool {
    if stamps.len() < 2 {
        return false;
    }
    let mut sessions_root: Option<PathBuf> = None;
    let mut origin: Option<(PathBuf, u64)> = None;
    for (file, _) in stamps {
        let Some(folder) = file.parent() else {
            return false;
        };
        let Some(folder_name) = folder.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some(root) = folder.parent().and_then(|p| p.canonicalize().ok()) else {
            return false;
        };
        match &sessions_root {
            Some(prev) if prev != &root => return false,
            None => sessions_root = Some(root),
            _ => {}
        }
        let h = head(file);
        let (Some(cwd), Some(created_at)) = (h.cwd, h.created_at) else {
            return false;
        };
        if !is_omp_cwd_folder_alias(folder_name, &cwd) {
            return false;
        }
        match &origin {
            Some((prev_cwd, prev_created)) if prev_cwd != &cwd || *prev_created != created_at => {
                return false;
            }
            None => origin = Some((cwd, created_at)),
            _ => {}
        }
    }
    true
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A transcript renamed away while omp held it open, and the whole rewrite omp left at
    /// the old path: the lookup takes the rewrite. Two files with records apart stay refused.
    #[test]
    fn duplicate_transcripts_resolve_to_the_rewrite_that_holds_all() {
        let dir = std::env::temp_dir().join(format!("steery-omp-split-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, ids: &[&str]| {
            let path = dir.join(name);
            let lines: Vec<String> = ids
                .iter()
                .map(|id| format!(r#"{{"type":"message","id":"{id}"}}"#))
                .collect();
            std::fs::write(&path, lines.join("\n")).unwrap();
            path
        };
        let renamed = write("renamed.jsonl", &["s", "a", "b"]);
        let rewrite = write("rewrite.jsonl", &["s", "a", "b", "c"]);
        let apart = write("apart.jsonl", &["s", "x"]);
        let both = [renamed.clone(), rewrite.clone()];
        assert_eq!(fullest(&both), Some(&rewrite));
        assert_eq!(fullest(&[rewrite.clone(), renamed]), Some(&rewrite));
        assert_eq!(fullest(&[rewrite, apart]), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An omp session split across `-Projects` and `--Users-aram-Projects--` inside
    /// `session-state/<ws>/.omp/agent/sessions/` resolves in both `find()` and `list()`
    /// (keeping `complete == true`), even when the stale copy carries a stray entry id.
    /// Two unrelated omp transcripts in non-alias folders or with different session headers
    /// stay refused.
    #[test]
    fn omp_cwd_folder_alias_splits_resolve_in_find_and_list() {
        let home = Home::new("omp-alias-split");
        let sessions =
            "session-state/00000000-0000-4000-8000-000000000001/.omp/agent/sessions";
        let header = r#"{"type":"session","version":3,"id":"s1","cwd":"/Users/aram/Projects","timestamp":"2026-12-24T14:00:00Z"}"#;
        let stale = home.write(
            &format!("{sessions}/-Projects/2026-12-24T14-00-00-000Z_s1.jsonl"),
            &[
                header.to_owned(),
                r#"{"type":"model_change","id":"stale-only","parentId":null,"timestamp":"2026-12-24T14:14:00Z"}"#.to_owned(),
                r#"{"type":"message","id":"m1","parentId":"stale-only","timestamp":"2026-12-24T14:14:01Z","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#.to_owned(),
            ],
        );
        let active = home.write(
            &format!("{sessions}/--Users-aram-Projects--/2026-12-24T14-00-00-000Z_s1.jsonl"),
            &[
                header.to_owned(),
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-24T14:14:01Z","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#.to_owned(),
                r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-24T17:03:00Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#.to_owned(),
                r#"{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-24T17:03:05Z","message":{"role":"user","content":[{"type":"text","text":"next"}]}}"#.to_owned(),
            ],
        );
        let omp = home.store(Harness::Omp, None).with_workspaces(&home.0);
        let list = listed(&omp, &[]);
        assert!(list.complete, "resolved omp alias split keeps listing complete");
        assert_eq!(ids(&list), ["s1"]);
        assert_eq!(
            list.sessions[0].transcripts[0].canonicalize().unwrap(),
            active.canonicalize().unwrap()
        );
        assert_eq!(
            omp.find("s1").unwrap().canonicalize().unwrap(),
            active.canonicalize().unwrap()
        );
        assert_ne!(
            stale.canonicalize().unwrap(),
            active.canonicalize().unwrap()
        );

        // Two transcripts with different session creation times stay refused.
        home.write(
            &format!("{sessions}/-Projects/2026-12-24T14-00-00-000Z_s2.jsonl"),
            &[
                r#"{"type":"session","version":3,"id":"s2","cwd":"/Users/aram/Projects","timestamp":"2026-12-24T14:00:00Z"}"#.to_owned(),
                r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-12-24T14:00:01Z","message":{"role":"user","content":[{"type":"text","text":"one"}]}}"#.to_owned(),
            ],
        );
        home.write(
            &format!("{sessions}/--Users-aram-Projects--/2026-12-24T15-00-00-000Z_s2.jsonl"),
            &[
                r#"{"type":"session","version":3,"id":"s2","cwd":"/Users/aram/Projects","timestamp":"2026-12-24T15:00:00Z"}"#.to_owned(),
                r#"{"type":"message","id":"b","parentId":null,"timestamp":"2026-12-24T15:00:01Z","message":{"role":"user","content":[{"type":"text","text":"two"}]}}"#.to_owned(),
            ],
        );
        let list2 = listed(&omp, &[]);
        assert!(!list2.complete);
        assert_eq!(ids(&list2), ["s1"]);
        assert!(omp.find("s2").is_err());
    }

    /// Duplicate-transcript resolution runs one `record_ids` pass per file on a diverged
    /// omp cwd-alias split (never two passes), caches the verdict by `(path, Mark)` stamps
    /// across repeated `list()` and `find()` calls, invalidates immediately when a file
    /// grows, and prunes entries once only one transcript remains.
    #[test]
    fn duplicate_resolution_caches_by_stamp_and_scans_once() {
        let home = Home::new("dup-cache");
        let sessions =
            "session-state/00000000-0000-4000-8000-000000000001/.omp/agent/sessions";
        let header = r#"{"type":"session","version":3,"id":"s1","cwd":"/Users/aram/Projects","timestamp":"2026-12-24T14:00:00Z"}"#;
        let stale = home.write(
            &format!("{sessions}/-Projects/2026-12-24T14-00-00-000Z_s1.jsonl"),
            &[
                header.to_owned(),
                r#"{"type":"model_change","id":"stale-only","parentId":null,"timestamp":"2026-12-24T14:14:00Z"}"#.to_owned(),
                r#"{"type":"message","id":"m1","parentId":"stale-only","timestamp":"2026-12-24T14:14:01Z","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#.to_owned(),
            ],
        );
        let active = home.write(
            &format!("{sessions}/--Users-aram-Projects--/2026-12-24T14-00-00-000Z_s1.jsonl"),
            &[
                header.to_owned(),
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-24T14:14:01Z","message":{"role":"user","content":[{"type":"text","text":"hello"}]}}"#.to_owned(),
                r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-24T17:03:00Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}"#.to_owned(),
                r#"{"type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-24T17:03:05Z","message":{"role":"user","content":[{"type":"text","text":"next"}]}}"#.to_owned(),
            ],
        );
        let omp = home.store(Harness::Omp, None).with_workspaces(&home.0);

        // First list() resolves diverged alias split with ONE record_ids scan per file (2, not 4).
        RECORD_IDS_SCANS.with(|c| c.set(0));
        let first = listed(&omp, &[]);
        assert_eq!(RECORD_IDS_SCANS.with(|c| c.get()), 2);
        assert_eq!(
            first.sessions[0].transcripts[0].canonicalize().unwrap(),
            active.canonicalize().unwrap()
        );

        // Subsequent list() and find() with unchanged stamps hit the cache with zero scans.
        RECORD_IDS_SCANS.with(|c| c.set(0));
        let second = listed(&omp, &[]);
        assert_eq!(
            second.sessions[0].transcripts[0].canonicalize().unwrap(),
            active.canonicalize().unwrap()
        );
        assert_eq!(
            omp.find("s1").unwrap().canonicalize().unwrap(),
            active.canonicalize().unwrap()
        );
        assert_eq!(
            RECORD_IDS_SCANS.with(|c| c.get()),
            0,
            "unchanged split transcripts must hit Duplicates cache"
        );

        // Appending more records to `stale` invalidates the stamp and flips the winner in 1 pass.
        home.append(
            &stale,
            &[
                r#"{"type":"message","id":"m4","parentId":"m1","timestamp":"2026-12-24T17:04:00Z","message":{"role":"user","content":[{"type":"text","text":"more 1"}]}}"#,
                r#"{"type":"message","id":"m5","parentId":"m4","timestamp":"2026-12-24T17:04:05Z","message":{"role":"user","content":[{"type":"text","text":"more 2"}]}}"#,
                r#"{"type":"message","id":"m6","parentId":"m5","timestamp":"2026-12-24T17:04:10Z","message":{"role":"user","content":[{"type":"text","text":"more 3"}]}}"#,
            ],
        );
        RECORD_IDS_SCANS.with(|c| c.set(0));
        let third = listed(&omp, &[]);
        assert_eq!(RECORD_IDS_SCANS.with(|c| c.get()), 2);
        assert_eq!(
            third.sessions[0].transcripts[0].canonicalize().unwrap(),
            stale.canonicalize().unwrap()
        );

        // Removing the duplicate file prunes the cached entry on the next list().
        std::fs::remove_file(&active).unwrap();
        RECORD_IDS_SCANS.with(|c| c.set(0));
        let fourth = listed(&omp, &[]);
        assert_eq!(RECORD_IDS_SCANS.with(|c| c.get()), 0);
        assert_eq!(
            fourth.sessions[0].transcripts[0].canonicalize().unwrap(),
            stale.canonicalize().unwrap()
        );
        assert!(
            omp.duplicates.lock().is_empty(),
            "single-file conversation must be pruned from Duplicates cache"
        );
    }
    use steery_sdk::wire::harness::{Event, Voice};

    /// A home of one test's own, gone once the test ends.
    pub(crate) struct Home(pub PathBuf);

    impl Home {
        pub(crate) fn new(name: &str) -> Self {
            static MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let made = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let home = std::env::temp_dir().join(format!(
                "steery-pi-family-{name}-{}-{made}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            Self(home)
        }

        /// A transcript at `path` under the home, one record a line.
        pub(crate) fn write<S: AsRef<str>>(&self, path: &str, records: &[S]) -> PathBuf {
            let file = self.0.join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            let lines: String = records
                .iter()
                .map(|record| format!("{}\n", record.as_ref()))
                .collect();
            std::fs::write(&file, lines).unwrap();
            file
        }

        /// More records at the end of a transcript.
        pub(crate) fn append<S: AsRef<str>>(&self, file: &Path, records: &[S]) {
            let mut open = std::fs::OpenOptions::new().append(true).open(file).unwrap();
            for record in records {
                std::io::Write::write_all(&mut open, format!("{}\n", record.as_ref()).as_bytes())
                    .unwrap();
            }
        }

        /// Every file and folder under the home as if last changed an hour ago: what a
        /// listing read of them is kept, as of a home nobody has touched for a while.
        pub(crate) fn age(&self) {
            let ago = SystemTime::now() - Duration::from_secs(3600);
            let mut left = vec![self.0.clone()];
            while let Some(path) = left.pop() {
                if path.is_dir() {
                    left.extend(
                        std::fs::read_dir(&path)
                            .unwrap()
                            .map(|entry| entry.unwrap().path()),
                    );
                }
                File::open(&path).unwrap().set_modified(ago).unwrap();
            }
        }

        /// The harness's conversations under this home, its own agent folder's.
        pub(crate) fn store(&self, harness: Harness, chosen: Option<PathBuf>) -> Store {
            let root = self.0.join(match harness {
                Harness::Omp => ".omp/agent",
                Harness::Pi => ".pi/agent",
            });
            Store::new(harness, &self.0, root, chosen)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `sessions/read` of a conversation, or of one of its sub-agents, on from `cursor`.
    pub(crate) fn read(
        store: &Store,
        id: &str,
        sub_agent: Option<&str>,
        cursor: Option<&str>,
    ) -> Events {
        store
            .read(Read {
                external_id: id.into(),
                sub_agent: sub_agent.map(str::to_owned),
                cursor: cursor.map(str::to_owned),
                tail: None,
            })
            .unwrap()
    }

    fn listed(store: &Store, transcripts: &[PathBuf]) -> Listed {
        store.list(List {
            seen_since: None,
            transcripts: transcripts.to_vec(),
            after: None,
        })
    }

    fn ids(listed: &Listed) -> Vec<&str> {
        listed
            .sessions
            .iter()
            .map(|session| session.external_id.as_str())
            .collect()
    }
    fn entry(id: &str, parent: Option<&str>, role: &str, said: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "message", "id": id, "parentId": parent,
                "timestamp": "2026-10-01T10:00:00Z",
                "message": {"role": role, "content": [{"type": "text", "text": said}],
                            "stopReason": "stop"}})
        )
    }

    fn words(events: &[Event]) -> Vec<&str> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Words {
                    voice: Voice::Person | Voice::Agent,
                    text,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A conversation is read along its active path: a read on from a cursor gives what
    /// followed it, and once the conversation went back to an earlier entry and on from
    /// there, the events start again from the beginning along the new path, and the
    /// abandoned branch is never read.
    #[test]
    fn a_conversation_is_read_along_its_active_path() {
        let home = std::env::temp_dir().join(format!("steery-pi-store-{}", std::process::id()));
        let folder = home.join(".pi/agent/sessions/--tmp--");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("2026-10-01T10-00-00-000Z_c1.jsonl");
        std::fs::write(
            &file,
            format!(
                "{}{}{}",
                "{\"type\":\"session\",\"version\":3,\"id\":\"c1\",\"cwd\":\"/tmp\",\"timestamp\":\"2026-10-01T10:00:00Z\"}\n",
                entry("a", None, "user", "first"),
                entry("b", Some("a"), "assistant", "answer one"),
            ),
        )
        .unwrap();
        let store = Store::new(Harness::Pi, &home, home.join(".pi/agent"), None);
        let read = |cursor: Option<String>| {
            store
                .read(Read {
                    external_id: "c1".into(),
                    sub_agent: None,
                    cursor,
                    tail: None,
                })
                .unwrap()
        };
        let first = read(None);
        assert_eq!(words(&first.events), ["first", "answer one"]);
        assert!(first.whole && !first.reset && !first.more);

        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        std::io::Write::write_all(
            &mut appended,
            entry("c", Some("b"), "user", "second").as_bytes(),
        )
        .unwrap();
        let on = read(Some(first.cursor.clone()));
        assert_eq!(words(&on.events), ["second"]);
        assert!(!on.reset && !on.whole);

        // Back to `b`'s parent and on from there: a branch.
        std::io::Write::write_all(
            &mut appended,
            entry("d", Some("a"), "assistant", "answer two").as_bytes(),
        )
        .unwrap();
        let branched = read(Some(on.cursor.clone()));
        assert!(branched.reset && branched.whole);
        assert_eq!(words(&branched.events), ["first", "answer two"]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// What a branch left behind spent is still given, once per response: the first read
    /// gives every answer's tokens, the abandoned one's included; a read on from its
    /// cursor gives only what was written since, on the path or off it.
    #[test]
    fn a_branch_left_behind_is_counted_once_per_response() {
        let home = std::env::temp_dir().join(format!("steery-pi-spent-{}", std::process::id()));
        let folder = home.join(".pi/agent/sessions/--tmp--");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("2026-10-01T10-00-00-000Z_c2.jsonl");
        let answer = |id: &str, parent: &str, output: u64| {
            format!(
                "{}\n",
                serde_json::json!({"type": "message", "id": id, "parentId": parent,
                    "timestamp": "2026-10-01T10:00:00Z",
                    "message": {"role": "assistant", "stopReason": "stop",
                        "content": [{"type": "text", "text": id}],
                        "usage": {"input": 10, "output": output}}})
            )
        };
        std::fs::write(
            &file,
            format!(
                "{}{}{}{}",
                "{\"type\":\"session\",\"version\":3,\"id\":\"c2\",\"timestamp\":\"2026-10-01T10:00:00Z\"}\n",
                entry("a", None, "user", "ask"),
                answer("b", "a", 5),
                answer("c", "a", 7),
            ),
        )
        .unwrap();
        let store = Store::new(Harness::Pi, &home, home.join(".pi/agent"), None);
        let read = |cursor: Option<String>| {
            store
                .read(Read {
                    external_id: "c2".into(),
                    sub_agent: None,
                    cursor,
                    tail: None,
                })
                .unwrap()
        };
        let spent = |events: &[Event]| {
            let mut spent: Vec<(String, u64)> = events
                .iter()
                .filter_map(|event| match event {
                    Event::Tokens {
                        response: Some(response),
                        output,
                        ..
                    } => Some((response.clone(), *output)),
                    _ => None,
                })
                .collect();
            spent.sort();
            spent
        };
        let first = read(None);
        assert_eq!(words(&first.events), ["ask", "c"], "the path alone is read");
        assert_eq!(
            spent(&first.events),
            [("b".to_owned(), 5), ("c".to_owned(), 7)],
            "the branch left behind spent too, each response once"
        );
        assert_eq!(first.after.as_deref(), Some("c"), "every entry was read");
        let again = read(Some(first.cursor.clone()));
        assert!(spent(&again.events).is_empty(), "nothing is counted twice");
        // The door: the same entries as the harness appended them, folded once each, and
        // a fold's cursor a read goes on from.
        let fold = |cursor: Option<String>, records: Vec<harness::Record>, quiet: u64| {
            store
                .fold(Fold {
                    external_id: "c2".into(),
                    sub_agent: None,
                    cursor,
                    records,
                    quiet,
                })
                .unwrap()
        };
        let record = |line: String| {
            let value: Value = serde_json::from_str(&line).unwrap();
            harness::Record {
                id: text(&value, "id").unwrap().to_owned(),
                value: Some(value),
            }
        };
        let door = fold(
            None,
            vec![
                record(entry("a", None, "user", "ask")),
                record(answer("b", "a", 5)),
                record(answer("c", "a", 7)),
            ],
            0,
        );
        assert_eq!(door.consumed, 3);
        assert_eq!(
            words(&door.events),
            ["ask", "b", "c"],
            "every branch, in append order"
        );
        assert_eq!(
            spent(&door.events),
            [("b".to_owned(), 5), ("c".to_owned(), 7)],
            "the door folds each response once, as the transcript's first read"
        );
        let read_on = read(Some(door.cursor.clone()));
        assert!(
            read_on.events.is_empty() && !read_on.reset,
            "the fold read every entry the read would"
        );
        assert_eq!(read_on.after.as_deref(), Some("c"));
        let gone = read(Some("f.0.zz".into()));
        assert!(
            gone.events.is_empty() && gone.cursor == "f.0.zz",
            "an entry not yet written waits"
        );
        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        std::io::Write::write_all(&mut appended, answer("d", "a", 9).as_bytes()).unwrap();
        let on = read(Some(again.cursor.clone()));
        assert!(on.reset, "the leaf moved to another branch");
        let counted: Vec<String> = spent(&on.events).into_iter().map(|(id, _)| id).collect();
        assert_eq!(
            counted,
            ["b", "c", "d"],
            "each response, said again, still once each"
        );

        // `d` came as its id alone: the fold reads it from the transcript.
        let more = fold(
            Some(door.cursor.clone()),
            vec![harness::Record {
                id: "d".into(),
                value: None,
            }],
            0,
        );
        assert_eq!(more.consumed, 1);
        assert_eq!(spent(&more.events), [("d".to_owned(), 9)]);
        assert!(read(Some(door.cursor)).reset, "`c` is off the path now");
        let after_d = read(Some(more.cursor));
        assert!(after_d.events.is_empty() && !after_d.reset);
        assert_eq!(after_d.after.as_deref(), Some("d"));
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// A long, branch-heavy transcript read for the first time is said in batches: what
    /// the branches left behind spent counts against the same bound as the path, so no
    /// read runs past its own, and the cursor goes on from where it stopped among them
    /// until every response off the path is given, each once.
    #[test]
    fn branches_left_behind_are_read_in_batches_and_each_once() {
        let home = std::env::temp_dir().join(format!("steery-pi-batches-{}", std::process::id()));
        let folder = home.join(".pi/agent/sessions/--tmp--");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("2026-10-01T10-00-00-000Z_c3.jsonl");
        let answer = |id: &str, said: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type": "message", "id": id, "parentId": "a",
                    "timestamp": "2026-10-01T10:00:00Z",
                    "message": {"role": "assistant", "stopReason": "stop",
                        "content": [{"type": "text", "text": said}],
                        "usage": {"input": 10, "output": 1}}})
            )
        };
        let mut text = format!(
            "{}{}",
            "{\"type\":\"session\",\"version\":3,\"id\":\"c3\",\"timestamp\":\"2026-10-01T10:00:00Z\"}\n",
            entry("a", None, "user", "ask"),
        );
        // Six branches, each leaving 1 MiB behind.
        for n in 0..6 {
            text.push_str(&answer(&format!("gone{n}"), &"x".repeat(1 << 20)));
        }
        text.push_str(&answer("kept", "the way it went"));
        std::fs::write(&file, text).unwrap();
        let store = Store::new(Harness::Pi, &home, home.join(".pi/agent"), None);
        let mut cursor = None;
        let mut responses = Vec::new();
        let mut reads = 0;
        loop {
            let read = store
                .read(Read {
                    external_id: "c3".into(),
                    sub_agent: None,
                    cursor,
                    tail: None,
                })
                .unwrap();
            reads += 1;
            assert!(!read.reset);
            responses.extend(read.events.iter().filter_map(|event| match event {
                Event::Tokens { response, .. } => response.clone(),
                _ => None,
            }));
            cursor = Some(read.cursor);
            if !read.more {
                break;
            }
            assert!(reads < 10, "a read that never ends");
        }
        assert!(reads > 1, "more than one batch");
        assert_eq!(
            responses,
            ["kept", "gone0", "gone1", "gone2", "gone3", "gone4", "gone5"]
        );
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// omp files a sub-agent inside its lead's folder, `<lead>/<job>.jsonl`, and one a
    /// sub-agent started inside that one's: each is the conversation's sub-agent, named
    /// for its job, with the `task` call that started it and the first line of what that
    /// call asked of it — by the job its result names, or while no result is written yet,
    /// by the task's name. None is a conversation, even where a moment names its file.
    #[test]
    fn sub_agents_are_their_conversations_and_never_conversations_of_their_own() {
        let home = Home::new("sub-agents");
        let lead = "01a10000-0000-7000-8000-000000000001";
        let scout = "01a10000-0000-7000-8000-000000000002";
        let probe = "01a10000-0000-7000-8000-000000000003";
        let filed = format!(".omp/agent/sessions/--tmp--/2026-10-09T10-00-00-000Z_{lead}");
        let lead_file = home.write(
            &format!("{filed}.jsonl"),
            &[
                r#"{"type":"title","v":1,"title":""}"#.to_owned(),
                format!(
                    r#"{{"type":"session","version":3,"id":"{lead}","timestamp":"2026-10-09T10:00:00Z","cwd":"/tmp"}}"#
                ),
                r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-09T10:00:00Z","message":{"role":"user","content":[{"type":"text","text":"map it"}]}}"#.to_owned(),
                r##"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-09T10:00:05Z","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":"toolu_1","name":"task","arguments":{"agent":"task","tasks":[{"name":"Scout","task":"# Target\nMap the dashboard\nwith pointers"}]}}]}}"##.to_owned(),
                r##"{"type":"message","id":"c","parentId":"b","timestamp":"2026-10-09T10:00:06Z","message":{"role":"toolResult","toolCallId":"toolu_1","toolName":"task","content":[{"type":"text","text":"started"}],"details":{"async":true,"progress":[{"index":0,"id":"Scout","status":"pending","assignment":"# Target\nMap the dashboard\nwith pointers"}]}}}"##.to_owned(),
            ],
        );
        let scout_file = home.write(
            &format!("{filed}/Scout.jsonl"),
            &[
                r#"{"type":"title","v":1,"title":""}"#.to_owned(),
                format!(
                    r#"{{"type":"session","version":3,"id":"{scout}","parentSession":"{}","timestamp":"2026-10-09T10:01:00Z","cwd":"/tmp"}}"#,
                    lead_file.display()
                ),
                r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-09T10:01:00Z","message":{"role":"user","attribution":"agent","content":[{"type":"text","text":"Complete assignment thoroughly:\n\n# Target\nMap the dashboard"}]}}"#.to_owned(),
                r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-09T10:01:05Z","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":"toolu_2","name":"task","arguments":{"agent":"explore","tasks":[{"name":"Probe","task":"Find the two readers"}]}}]}}"#.to_owned(),
            ],
        );
        home.write(
            &format!("{filed}/Scout/Scout.Probe.jsonl"),
            &[
                format!(
                    r#"{{"type":"session","version":3,"id":"{probe}","parentSession":"{}","timestamp":"2026-10-09T10:02:00Z","cwd":"/tmp"}}"#,
                    scout_file.display()
                ),
                r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-09T10:02:00Z","message":{"role":"user","attribution":"agent","content":[{"type":"text","text":"Find the two readers"}]}}"#.to_owned(),
                r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-09T10:02:09Z","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"found two"}]}}"#.to_owned(),
            ],
        );
        let store = home.store(Harness::Omp, None);
        let sub_agent = |external_id: &str,
                         lead: Option<&str>,
                         name: &str,
                         task: &str,
                         started_at: &str,
                         started_by: &str,
                         file: PathBuf| SubAgent {
            external_id: external_id.to_owned(),
            lead: lead.map(str::to_owned),
            name: Some(name.to_owned()),
            task: Some(task.to_owned()),
            started_at: millis(started_at),
            started_by: Some(started_by.to_owned()),
            transcripts: vec![file],
        };
        let mut expected = vec![
            sub_agent(
                scout,
                None,
                "Scout",
                "Map the dashboard",
                "2026-10-09T10:01:00Z",
                "toolu_1",
                scout_file.clone(),
            ),
            sub_agent(
                probe,
                Some(scout),
                "Scout.Probe",
                "Find the two readers",
                "2026-10-09T10:02:00Z",
                "toolu_2",
                home.0.join(format!("{filed}/Scout/Scout.Probe.jsonl")),
            ),
        ];

        // A moment named the sub-agent's file: still no conversation of its own.
        let first = listed(&store, std::slice::from_ref(&scout_file));
        assert_eq!(ids(&first), [lead]);
        assert!(first.complete && first.excluded.is_empty());
        assert_eq!(first.sessions[0].sub_agents, expected);

        let probed = read(&store, lead, Some(probe), None);
        assert!(probed.events.iter().any(|event| matches!(
            event,
            Event::Words { voice: Voice::Agent, text, .. } if text == "found two"
        )));

        // The sub-agent's own door: its entries fold to what its transcript reads.
        let fold = |sub_agent: &str| {
            let records = [
                r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-09T10:02:00Z","message":{"role":"user","attribution":"agent","content":[{"type":"text","text":"Find the two readers"}]}}"#,
                r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-09T10:02:09Z","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"found two"}]}}"#,
            ]
            .map(|line| harness::Record {
                id: if line.contains(r#""id":"a""#) { "a" } else { "b" }.into(),
                value: Some(serde_json::from_str(line).unwrap()),
            });
            store
                .fold(Fold {
                    external_id: lead.into(),
                    sub_agent: Some(sub_agent.into()),
                    cursor: None,
                    records: records.into(),
                    quiet: 0,
                })
                .unwrap()
        };
        let folded = fold(probe);
        assert_eq!(folded.consumed, 2);
        assert_eq!(
            folded.events, probed.events,
            "door and transcript say the same"
        );
        let unlisted = fold("nobody-yet");
        assert!(
            unlisted.consumed == 0 && unlisted.events.is_empty(),
            "a sub-agent no listing names waits"
        );

        // The lead starts another: read on from where its transcript was read.
        home.append(
            &lead_file,
            &[r#"{"type":"message","id":"d","parentId":"c","timestamp":"2026-10-09T10:03:00Z","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","id":"toolu_3","name":"task","arguments":{"agent":"task","tasks":[{"name":"Second","task":"Check the other one"}]}}]}}"#],
        );
        let second = home.write(
            &format!("{filed}/Second.jsonl"),
            &[format!(
                r#"{{"type":"session","version":3,"id":"second","parentSession":"{}","timestamp":"2026-10-09T10:03:01Z"}}"#,
                lead_file.display()
            )],
        );
        expected.push(sub_agent(
            "second",
            None,
            "Second",
            "Check the other one",
            "2026-10-09T10:03:01Z",
            "toolu_3",
            second,
        ));
        assert_eq!(listed(&store, &[]).sessions[0].sub_agents, expected);

        // Nobody touched the home for an hour: its listing is kept and said again as it
        // was, and a sub-agent filed since in a folder it read is said at once though
        // neither its lead nor the conversation's own folder changed.
        home.age();
        assert_eq!(listed(&store, &[]).sessions[0].sub_agents, expected);
        assert_eq!(listed(&store, &[]).sessions[0].sub_agents, expected, "kept");
        let third = home.write(
            &format!("{filed}/Scout/Scout.Third.jsonl"),
            &[format!(
                r#"{{"type":"session","version":3,"id":"third","parentSession":"{}","timestamp":"2026-10-09T10:04:00Z"}}"#,
                scout_file.display()
            )],
        );
        expected.push(SubAgent {
            external_id: "third".into(),
            lead: Some(scout.into()),
            name: Some("Scout.Third".into()),
            task: None,
            started_at: millis("2026-10-09T10:04:00Z"),
            started_by: None,
            transcripts: vec![third],
        });
        assert_eq!(listed(&store, &[]).sessions[0].sub_agents, expected);

        // Adding a sibling conversation in the same project folder changes the parent folder's
        // mtime, but must not evict an existing cached conversation whose own sub-agent folder
        // is still absent; creating that conversation's sub-agent folder later invalidates it.
        let solo_filed = ".omp/agent/sessions/--tmp--/2026-10-09T10-05-00-000Z_solo";
        let solo_file = home.write(
            &format!("{solo_filed}.jsonl"),
            &[
                r#"{"type":"title","v":1,"title":"Solo"}"#.to_owned(),
                r#"{"type":"session","version":3,"id":"solo","timestamp":"2026-10-09T10:05:00Z","cwd":"/tmp"}"#.to_owned(),
            ],
        );
        home.age();
        assert_eq!(listed(&store, &[]).sessions.len(), 2);
        // Deduplication check: lead's present marks contain each path once even with multiple sub-agents.
        {
            let kept = store.sessions.lock();
            let (_, lead_marks) = kept.get(&lead_file).expect("lead is cached");
            let unique: HashSet<&PathBuf> = lead_marks.present.iter().map(|(p, _)| p).collect();
            assert_eq!(
                unique.len(),
                lead_marks.present.len(),
                "present marks must be deduplicated"
            );
            assert!(
                lead_marks.absent.is_empty(),
                "absent sub-agent folders under an already-tracked present folder need no AbsentDir"
            );
            assert!(kept.contains_key(&solo_file), "solo is cached");
        }
        // Add an unrelated sibling in the same project folder and verify solo stays cached.
        home.write(
            ".omp/agent/sessions/--tmp--/2026-10-09T10-06-00-000Z_sibling.jsonl",
            &[r#"{"type":"session","version":3,"id":"sibling","timestamp":"2026-10-09T10:06:00Z","cwd":"/tmp"}"#],
        );
        let mut stats = StatCache::default();
        let solo_mark = Mark::at(&solo_file);
        assert!(
            store
                .sessions
                .again(&solo_file, solo_mark, &mut stats)
                .is_some(),
            "adding a sibling conversation must not evict cached solo"
        );
        // Now create solo's own sub-agent folder -> solo must invalidate and report the sub-agent.
        let solo_sub = home.write(
            &format!("{solo_filed}/Helper.jsonl"),
            &[format!(
                r#"{{"type":"session","version":3,"id":"solo-helper","parentSession":"{}","timestamp":"2026-10-09T10:07:00Z"}}"#,
                solo_file.display()
            )],
        );
        let after_solo_sub = listed(&store, &[]);
        let solo_listed = after_solo_sub
            .sessions
            .iter()
            .find(|s| s.external_id == "solo")
            .expect("solo listed");
        assert_eq!(solo_listed.sub_agents.len(), 1);
        assert_eq!(solo_listed.sub_agents[0].external_id, "solo-helper");
        assert_eq!(solo_listed.sub_agents[0].transcripts, vec![solo_sub]);
    }

    /// omp's title is the one it keeps current at the head of its file, else the one the
    /// conversation started with; pi's is its newest `session_info` name, else what its
    /// person asked for first. Each reads the same file its own way.
    #[test]
    fn each_harness_titles_its_conversations_its_own_way() {
        let home = Home::new("titles");
        let both = [
            r#"{"type":"title","v":1,"title":"What omp calls it","source":"auto"}"#,
            r#"{"type":"session","version":3,"id":"t1","title":"What it was called first","cwd":"/tmp","timestamp":"2026-10-09T10:00:00Z"}"#,
            r#"{"type":"session_info","id":"b","parentId":null,"name":"What pi calls it"}"#,
            r#"{"type":"message","id":"c","parentId":"b","timestamp":"2026-10-09T10:00:01Z","message":{"role":"user","content":[{"type":"text","text":"fix the build"}]}}"#,
        ];
        home.write(
            ".omp/agent/sessions/--tmp--/2026-10-09T10-00-00-000Z_t1.jsonl",
            &both,
        );
        home.write(
            ".pi/agent/sessions/--tmp--/2026-10-09T10-00-00-000Z_t1.jsonl",
            &both,
        );
        home.write(
            ".omp/agent/sessions/--tmp--/2026-10-09T10-00-00-000Z_t2.jsonl",
            &[
                r#"{"type":"title","v":1,"title":""}"#,
                r#"{"type":"session","version":3,"id":"t2","title":"What it was called first","timestamp":"2026-10-09T10:00:00Z"}"#,
            ],
        );
        home.write(
            ".pi/agent/sessions/--tmp--/2026-10-09T10-00-00-000Z_t2.jsonl",
            &[
                r#"{"type":"session","version":3,"id":"t2","timestamp":"2026-10-09T10:00:00Z"}"#,
                r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-09T10:00:01Z","message":{"role":"toolResult","toolCallId":"k1","content":[{"type":"text","text":"total 320"}]}}"#,
                r#"{"type":"message","id":"b","parentId":"a","timestamp":"2026-10-09T10:00:02Z","message":{"role":"user","content":[{"type":"text","text":"why pi never got the steery skill"}]}}"#,
                r#"{"type":"session_info","id":"c","parentId":"b","name":"For a while"}"#,
                r#"{"type":"session_info","id":"d","parentId":"c"}"#,
            ],
        );
        let titles = |harness| {
            let mut titles: Vec<(String, Option<String>)> = listed(&home.store(harness, None), &[])
                .sessions
                .into_iter()
                .map(|session| (session.external_id, session.title))
                .collect();
            titles.sort();
            titles
        };
        let title = |id: &str, title: &str| (id.to_owned(), Some(title.to_owned()));
        assert_eq!(
            titles(Harness::Omp),
            [
                title("t1", "What omp calls it"),
                title("t2", "What it was called first")
            ]
        );
        assert_eq!(
            titles(Harness::Pi),
            [
                title("t1", "What pi calls it"),
                title("t2", "why pi never got the steery skill")
            ]
        );
    }

    /// A conversation is found wherever the harness was told to keep it, straight in that
    /// folder: pi's `sessionDir` (`~` its person's home), `PI_CODING_AGENT_SESSION_DIR`, and
    /// the folder of a transcript a moment named, remembered from then on. A chosen folder
    /// that is one of the agent folder's own is walked once; two transcripts for one id
    /// are neither listed, and the listing says it is not complete. The lookup takes one that
    /// holds every record of the other, and refuses two that each hold records of their own.
    #[test]
    fn conversations_are_found_wherever_the_harness_was_told_to_keep_them() {
        let home = Home::new("chosen");
        let transcript = |folder: &str, id: &str| {
            home.write(
                &format!("{folder}/2026-10-09T10-00-00-000Z_{id}.jsonl"),
                &[
                    format!(
                        r#"{{"type":"session","version":3,"id":"{id}","cwd":"/tmp/pi","timestamp":"2026-10-09T10:00:00Z"}}"#
                    ),
                    r#"{"type":"message","id":"a","parentId":null,"timestamp":"2026-10-09T10:00:01Z","message":{"role":"user","content":[{"type":"text","text":"where pi keeps it"}]}}"#.to_owned(),
                ],
            )
        };
        let settings = |dir: &str| {
            std::fs::create_dir_all(home.0.join(".pi/agent")).unwrap();
            std::fs::write(
                home.0.join(".pi/agent/settings.json"),
                serde_json::json!({ "sessionDir": dir }).to_string(),
            )
            .unwrap();
        };
        let managed = transcript(
            "session-state/00000000-0000-4000-8000-000000000001/.omp/agent/sessions/--tmp--",
            "managed",
        );
        let restart = || home.store(Harness::Omp, None).with_workspaces(&home.0);
        assert_eq!(ids(&listed(&restart(), std::slice::from_ref(&managed))), ["managed"]);
        assert_eq!(restart().find("managed").unwrap(), managed.canonicalize().unwrap());

        // Harness::Pi also reads workspace session-state and both omp/pi canonicalize a symlinked
        // overlay `sessions` dir so transcripts keep their lasting canonical path without duplicates.
        let pi_managed = transcript(
            "session-state/00000000-0000-4000-8000-000000000001/.pi/agent/sessions/--tmp--",
            "pi-managed",
        );
        let pi = home.store(Harness::Pi, None).with_workspaces(&home.0);
        assert_eq!(
            pi.find("pi-managed").unwrap(),
            pi_managed.canonicalize().unwrap()
        );
        std::fs::remove_file(&pi_managed).unwrap();
        #[cfg(unix)]
        {
            let overlay_omp = home.0.join("overlay-omp");
            std::fs::create_dir_all(&overlay_omp).unwrap();
            std::os::unix::fs::symlink(
                home.0.join("session-state/00000000-0000-4000-8000-000000000001/.omp/agent/sessions"),
                overlay_omp.join("sessions"),
            )
            .unwrap();
            let overlay_store = Store::new(Harness::Omp, &home.0, overlay_omp, None)
                .with_workspaces(&home.0);
            assert_eq!(
                overlay_store.find("managed").unwrap(),
                managed.canonicalize().unwrap(),
                "symlinked overlay sessions root must canonicalize and deduplicate against workspace state"
            );
        }

        settings("~/elsewhere");
        let file = transcript("elsewhere", "p1");
        let found = listed(&pi, &[]);
        assert_eq!(ids(&found), ["p1"]);
        assert_eq!(found.sessions[0].cwd.as_deref(), Some(Path::new("/tmp/pi")));
        assert_eq!(
            found.sessions[0].title.as_deref(),
            Some("where pi keeps it")
        );
        // Found where the folder resolves: on a Mac the temporary folder is behind `/var`,
        // a link to `/private/var`.
        assert_eq!(pi.find("p1").unwrap(), file.canonicalize().unwrap());

        std::fs::remove_file(&file).unwrap();
        let own = transcript(".pi/agent/sessions/--tmp-pi--", "p1");
        settings(own.parent().unwrap().to_str().unwrap());
        let once = listed(&pi, &[]);
        assert_eq!(ids(&once), ["p1"]);
        assert!(once.complete);

        let again = transcript(".pi/agent/sessions/--tmp-pi-again--", "p1");
        let twice = listed(&pi, &[]);
        assert!(ids(&twice).is_empty() && !twice.complete);
        let add = |file: &Path, id: &str| {
            let mut held = std::fs::read_to_string(file).unwrap();
            held.push_str(&format!("\n{{\"type\":\"message\",\"id\":\"{id}\"}}\n"));
            std::fs::write(file, held).unwrap();
        };
        add(&again, "b");
        assert_eq!(
            pi.find("p1").unwrap().canonicalize().unwrap(),
            again.canonicalize().unwrap()
        );
        add(&own, "c");
        assert!(pi.find("p1").is_err());

        let omp = home.store(Harness::Omp, Some(home.0.join("by-environment")));
        transcript("by-environment", "o1");
        let outside = transcript("outside", "o2");
        assert_eq!(ids(&listed(&omp, &[])), ["o1"]);
        let named = listed(&omp, std::slice::from_ref(&outside));
        let mut found = ids(&named);
        found.sort_unstable();
        assert_eq!(found, ["o1", "o2"]);
        assert_eq!(ids(&listed(&omp, &[])).len(), 2, "remembered");
        std::fs::rename(outside.parent().unwrap(), home.0.join("renamed")).unwrap();
        let gone = listed(&omp, &[]);
        assert_eq!(ids(&gone), ["o1"]);
        assert!(gone.complete, "a folder that is gone hides nothing");
    }

    #[cfg(unix)]
    #[test]
    fn transcript_readers_refuse_symlink_files() {
        use std::os::unix::fs::symlink;

        let dir = std::env::temp_dir().join(format!(
            "steery-pi-transcript-sym-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let real = dir.join("real.jsonl");
        std::fs::write(
            &real,
            "{\"type\":\"session\",\"id\":\"s1\",\"title\":\"Secret Title\",\"cwd\":\"/tmp\",\"timestamp\":\"2026-12-30T00:00:00Z\"}\n\
             {\"type\":\"session_info\",\"name\":\"Secret Name\"}\n",
        )
        .unwrap();
        let link = dir.join("2026-12-30_s1.jsonl");
        symlink(&real, &link).unwrap();

        assert_eq!(head(&link).id, None);
        assert_eq!(pi_title(&link), None);
        assert!(Started::default().read_on(&link).is_err());
        assert!(record_ids(&link).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
