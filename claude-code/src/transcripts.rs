//! Claude Code's conversations, from their transcripts: `<root>/projects/<folder>/<id>.jsonl`,
//! the folder named for the directory the conversation runs in, and the `projects` folder
//! of any other configuration root Claude Code's own moments named a transcript in.
//!
//! A transcript is one JSON record per line, appended; a conversation resumed goes on in
//! the same file, under the same id. A sub-agent's transcript is filed under its
//! conversation's, `<folder>/<id>/subagents/agent-<agent>.jsonl`, with the
//! `agent-<agent>.meta.json` Claude Code writes beside it naming its type, the description
//! its lead gave it, the call that started it and, for one another sub-agent started, that
//! sub-agent (`parentAgentId`): those are the conversation's sub-agents, never
//! conversations of their own. Nor is a run a program started (`claude -p`, any
//! agent-SDK caller), which every record of it says as `entrypoint: sdk-cli` until a
//! person carries it on, whose records say `cli` from then on.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{BufRead as _, BufReader, Read as _, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;
use steery_driver_common::lines::{Line, RECORD, capped, consumed, first_whole};
use steery_driver_common::quiet::{Quiet, Stamp};
use steery_driver_common::receipt::DELIVERED;
use steery_driver_common::tree::{Cursor, Trees, Walk};
use steery_sdk::wire::harness::{Events, List, Listed, Locate, Located, Read, Session, SubAgent};
use steery_sdk::Error;

use crate::context::{Now, Tails};
use crate::events::{self, Reading, Starts, Turn, agent_file, agent_id, millis, one_line, text};
use crate::tree::Records;

/// The longest record read for what a conversation's head says. A line is a whole message
/// with its metadata, and the directory sits past what a person typed.
const HEAD_RECORD: usize = 64 << 10;
/// How many opening records say how a conversation began: when, and from where
/// (`entrypoint`). The first few are queue bookkeeping and hook attachments; the field
/// appears by the third record of a headless run and the sixth of a session somebody
/// opened.
const OPENING: usize = 16;
/// How many opening records of a sub-agent's transcript are read for when it began and
/// what it was asked.
const AGENT_OPENING: usize = 48;
/// How much of a transcript's end is read for its newest `entrypoint`: every user and
/// assistant record carries one, and a few of them fit in this.
const ENTRYPOINT_TAIL: u64 = 256 << 10;
/// What Claude Code calls itself where a program started it rather than a person.
const HEADLESS: &str = "sdk-cli";
/// The records that name a conversation, how each opens and the field holding its name,
/// in the order Claude Code reads them for the name it shows: the session's name (renamed,
/// or chosen for it as it began), the title its person gave it, then the title Claude Code
/// wrote for it. Claude Code appends one whenever the name changes; the last of each kind
/// stands, and the first kind a transcript holds names it.
const NAMES: [(&[u8], &str); 3] = [
    (br#"{"type":"agent-name""#, "agentName"),
    (br#"{"type":"custom-title""#, "customTitle"),
    (br#"{"type":"ai-title""#, "aiTitle"),
];

/// Claude Code's conversations here: its configuration root, the other `projects` folders
/// its moments named, each folder's listing, kept while the folder stands as it did, what
/// each transcript's head says, kept while the file only grows, where each fork came from
/// once that is settled, each transcript's tree as far as it was read, what each
/// transcript's end says it stands at now ([`Tails`]), and the reads that said nothing.
pub struct Store {
    root: PathBuf,
    workspaces: Option<PathBuf>,
    named: Mutex<BTreeSet<PathBuf>>,
    listings: Mutex<HashMap<PathBuf, Kept<Arc<[PathBuf]>>>>,
    /// Every transcript the last `sessions/list` filed, by its id: none where it missed a
    /// folder.
    filing: Mutex<BTreeMap<String, Vec<PathBuf>>>,
    heads: Mutex<HashMap<PathBuf, Kept<Head>>>,
    owned: Mutex<HashMap<PathBuf, Kept<HashSet<String>>>>,
    agents: Mutex<HashMap<PathBuf, Kept<Agent>>>,
    /// The work each transcript's calls left running, for the reads that follow.
    starts: Mutex<HashMap<PathBuf, Starts>>,
    origins: Mutex<HashMap<PathBuf, Kept<Option<Origin>>>>,
    trees: Trees<Records>,
    tails: Tails,
    quiet: Quiet,
}

/// What was read of one file, and the file as it was then.
struct Kept<T> {
    stamp: Stamp,
    value: T,
}

/// Where a fork came from: the conversation whose records it opens with, copied under the
/// uuids they have there, and the uuid of its own first record, once it wrote one.
#[derive(Clone)]
struct Origin {
    parent: String,
    own: Option<String>,
}

/// The conversations filed once whose first record has a uuid, by that uuid.
type Kin = HashMap<String, Vec<(String, PathBuf)>>;

/// Every transcript filed as a conversation, by the id it is filed under.
struct Filed {
    by_id: BTreeMap<String, Vec<PathBuf>>,
    /// Every folder was read whole.
    complete: bool,
    /// Each `projects` folder and each folder in them.
    listed: Vec<PathBuf>,
}

/// What one transcript says of its conversation.
#[derive(Clone)]
struct Facts {
    head: Head,
    /// A program started it, and no person carried it on.
    headless: bool,
    /// When it last changed, in milliseconds since 1970.
    updated_at: u64,
    /// The transcript as it stood before its head was read.
    stamp: Stamp,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            tails: Tails::new(&root),
            root,
            workspaces: None,
            named: Mutex::new(BTreeSet::new()),
            listings: Mutex::new(HashMap::new()),
            filing: Mutex::new(BTreeMap::new()),
            heads: Mutex::new(HashMap::new()),
            owned: Mutex::new(HashMap::new()),
            agents: Mutex::new(HashMap::new()),
            starts: Mutex::new(HashMap::new()),
            origins: Mutex::new(HashMap::new()),
            trees: Trees::default(),
            quiet: Quiet::default(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Include per-workspace managed session-state directories under `<config>/session-state`.
    pub fn with_workspaces(mut self, config: &Path) -> Self {
        self.workspaces = Some(config.to_path_buf());
        self
    }

    /// Where the conversation `transcript` holds stands now, as its end says it.
    pub fn now(&self, transcript: &Path) -> Now {
        self.tails.now(transcript)
    }

    /// `sessions/list`: every conversation updated since `seen_since`.
    pub fn list(&self, list: List) -> Listed {
        self.remember(&list.transcripts);
        let filed = self.filed(None);
        let mut complete = filed.complete;
        let mut sessions = Vec::new();
        let mut excluded = Vec::new();
        let walked: HashSet<PathBuf> = filed.by_id.values().flatten().cloned().collect();
        // A read that said nothing is answered again only while its conversation is still
        // filed once, at the transcript it was read from.
        self.quiet.keep(|id, _, at| {
            filed
                .by_id
                .get(id)
                .is_some_and(|files| files.as_slice() == at)
        });
        *lock(&self.filing) = if filed.complete {
            filed.by_id.clone()
        } else {
            BTreeMap::new()
        };
        let kin = self.kin(&filed.by_id);
        let kin = |first: &str| kin.get(first).cloned().unwrap_or_default();
        for (id, files) in filed.by_id {
            let mut read = Vec::new();
            for file in files {
                match self.facts(&id, &file) {
                    Some(facts) => read.push((file, facts)),
                    None => complete = false,
                }
            }
            if read.is_empty()
                || list
                    .seen_since
                    .is_some_and(|since| read.iter().all(|(_, facts)| facts.updated_at < since))
            {
                continue;
            }
            read.retain(|(_, facts)| !facts.headless);
            match read.as_slice() {
                [] => excluded.push(id),
                [(file, facts)] => sessions.push(self.described(&id, file, facts, &kin)),
                // Two transcripts answering to one id name it ambiguously: neither is read.
                _ => complete = false,
            }
        }
        lock(&self.heads).retain(|file, _| walked.contains(file));
        let listed: HashSet<&PathBuf> = filed.listed.iter().collect();
        lock(&self.listings).retain(|folder, _| listed.contains(folder));
        let owned_dirs: HashSet<PathBuf> = filed
            .listed
            .iter()
            .filter(|path| path.file_name().is_some_and(|name| name == "projects"))
            .filter_map(|projects| projects.parent())
            .map(crate::registry::steery_dir)
            .collect();
        lock(&self.owned).retain(|dir, _| owned_dirs.contains(dir));
        lock(&self.agents).retain(|file, _| regular(file));
        lock(&self.starts).retain(|file, _| regular(file));
        lock(&self.origins).retain(|file, _| walked.contains(file));
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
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
        Ok(Located {
            session: self.session(&locate.external_id)?,
        })
    }

    /// Conversation `id`, as `sessions/locate` answers it.
    pub fn session(&self, id: &str) -> Result<Session, Error> {
        let (file, facts) = self.find(id)?;
        Ok(self.described(id, &file, &facts, &|first| self.kin_now(first)))
    }

    /// The transcript conversation `id` is.
    pub fn transcript(&self, id: &str) -> Result<PathBuf, Error> {
        self.find(id).map(|(file, _)| file)
    }

    /// `sessions/read`: the events of a conversation, or of one of its sub-agents. The
    /// same read that said nothing is answered again without finding or reading the
    /// transcript ([`Quiet`]) while the transcript read stands as it did, and the
    /// conversation's own where a sub-agent's is read (it decides whether a person is in
    /// the conversation); and while `sessions/list` still files the conversation once, at
    /// the same transcript. A read from the end of a transcript reads no record, so
    /// nothing else, neither the `subagents` folder nor the time, decides what it says.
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
        let (file, facts) = self.find(&read.external_id)?;
        let mut stands = vec![(file.clone(), facts.stamp)];
        let agents = file.with_extension("").join("subagents");
        let fork = match read.sub_agent {
            None => self
                .origin(&read.external_id, &file, &facts, &|first| {
                    self.kin_now(first)
                })
                .and_then(|origin| Some((origin.parent, origin.own?))),
            Some(_) => None,
        };
        let (file, own) = match &read.sub_agent {
            None => (file, false),
            Some(agent) => {
                let path = agent_file(&agents, agent);
                // A sub-agent's id becomes one component of a path: one, or nothing.
                let stamp = agent_id(agent).then(|| Stamp::at(&path)).flatten();
                let Some(stamp) = stamp.filter(|_| regular(&path)) else {
                    return Err(Error::refused(steery_sdk::refusal::Word::Gone, format!(
                        "Claude Code has no sub-agent {agent} in {}",
                        read.external_id
                    )));
                };
                stands.push((path.clone(), stamp));
                (path, true)
            }
        };
        let stamp = stands.last().map(|(_, stamp)| *stamp);
        let (events, held) = read_from(
            &self.trees,
            &file,
            &Reading {
                own,
                agents,
                window: self.tails.window(),
                starts: lock(&self.starts).entry(file.clone()).or_default().clone(),
                fork,
            },
            stamp,
            read.cursor.as_deref(),
            read.tail,
        )?;
        // A read that held an error back says the same again only once the transcript
        // stood still: until then time alone decides it, so nothing is remembered of it.
        if let Some(cursor) = read.cursor.as_deref()
            && !held
            && events.cursor == cursor
            && events.events.is_empty()
            && !events.more
            && !events.reset
        {
            let filed = vec![stands[0].0.clone()];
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

    /// The one transcript conversation `id` is: of those filed under it, the one a person
    /// is in. Those the last `sessions/list` filed while each is still there: the runtime
    /// lists before it asks anything of each conversation in a sweep, so a second
    /// transcript under the same id is seen at the next list. Else every folder is looked
    /// in. Measured 2026-10-17 on a Mac with 795 transcripts in 118 folders: looking in
    /// every folder was 3.5 ms of each `held`.
    fn find(&self, id: &str) -> Result<(PathBuf, Facts), Error> {
        let filed = lock(&self.filing)
            .get(id)
            .filter(|files| files.iter().all(|file| regular(file)))
            .cloned();
        let files =
            filed.unwrap_or_else(|| self.filed(Some(id)).by_id.remove(id).unwrap_or_default());
        self.person(id, files)
    }

    /// Of `files`, those filed under conversation `id`, the one a person is in.
    fn person(&self, id: &str, files: Vec<PathBuf>) -> Result<(PathBuf, Facts), Error> {
        if files.is_empty() {
            return Err(Error::refused(steery_sdk::refusal::Word::Gone, format!("Claude Code has no conversation {id} here")));
        }
        let mut people: Vec<(PathBuf, Facts)> = files
            .into_iter()
            .filter_map(|file| self.facts(id, &file).map(|facts| (file, facts)))
            .filter(|(_, facts)| !facts.headless)
            .collect();
        match people.len() {
            0 => Err(Error::refused(steery_sdk::refusal::Word::Gone, format!("Claude Code's {id} is a run that no person is in"))),
            1 => Ok(people.remove(0)),
            _ => Err(steery_driver_common::outcome::unclassified(format!("more than one Claude Code transcript has the id {id}"))),
        }
    }

    /// A conversation as `sessions/list` says it; `kin` names the conversations whose
    /// first record has a uuid.
    fn described(
        &self,
        id: &str,
        file: &Path,
        facts: &Facts,
        kin: &dyn Fn(&str) -> Vec<(String, PathBuf)>,
    ) -> Session {
        let head = &facts.head;
        Session {
            external_id: id.to_owned(),
            cwd: head.cwd.clone(),
            title: head.title().or_else(|| head.asked.clone()),
            created_at: head.created_at,
            updated_at: facts.updated_at,
            transcripts: vec![file.to_owned()],
            parent: self
                .origin(id, file, facts, kin)
                .map(|origin| origin.parent),
            app: head
                .entrypoint
                .as_deref()
                .is_some_and(|entrypoint| entrypoint.starts_with("claude-desktop")),
            sub_agents: self.sub_agents(file),
        }
    }

    /// Each conversation filed once, by the uuid of its first record.
    fn kin(&self, by_id: &BTreeMap<String, Vec<PathBuf>>) -> Kin {
        let mut kin = Kin::new();
        for (id, files) in by_id {
            let [file] = files.as_slice() else {
                continue;
            };
            if let Some(facts) = self.facts(id, file)
                && !facts.headless
                && let Some(first) = facts.head.first_uuid
            {
                kin.entry(first)
                    .or_default()
                    .push((id.clone(), file.clone()));
            }
        }
        kin
    }

    /// The conversations whose first record is `first`, among those the last
    /// `sessions/list` filed, else every folder's.
    fn kin_now(&self, first: &str) -> Vec<(String, PathBuf)> {
        let filing = lock(&self.filing).clone();
        let by_id = if filing.is_empty() {
            self.filed(None).by_id
        } else {
            filing
        };
        self.kin(&by_id).remove(first).unwrap_or_default()
    }

    /// Where conversation `id`, filed at `file`, was forked from, if it was: kept for the
    /// file once settled, which a fork is once it wrote a record of its own, and anything
    /// else at once; a fork with none of its own yet is kept while its file stands as it is.
    fn origin(
        &self,
        id: &str,
        file: &Path,
        facts: &Facts,
        kin: &dyn Fn(&str) -> Vec<(String, PathBuf)>,
    ) -> Option<Origin> {
        let settled = |origin: &Option<Origin>| origin.as_ref().is_none_or(|o| o.own.is_some());
        if let Some(kept) = lock(&self.origins).get(file).filter(|kept| {
            kept.stamp.file() == facts.stamp.file()
                && (settled(&kept.value) || kept.stamp == facts.stamp)
        }) {
            return kept.value.clone();
        }
        let origin = self.trace(id, file, facts, kin);
        lock(&self.origins).insert(
            file.to_owned(),
            Kept {
                stamp: facts.stamp,
                value: origin.clone(),
            },
        );
        origin
    }

    /// Where a conversation was forked from. Claude Code's fork (`--fork-session`) opens a
    /// new transcript with copies of its parent's records, each under the uuid it has in
    /// the parent, and names no parent. The parent is a conversation that holds its first
    /// record: the one an opening record says wrote it ([`Head::copied_from`]), or one
    /// filed before it whose own first record is that one. Of those, the one holding the
    /// longest run of its opening records is the parent, the older on a tie (a fork made
    /// beside it holds no more of them), and the first record after that run is its own.
    /// A conversation filed later than it is never its parent: a parent that went on after
    /// the fork reads as the fork's fork otherwise; where the file system keeps no time a
    /// file was made, only the writer an opening record names is. Only the candidates are
    /// read whole, and the conversation itself only as far as its first record of its own.
    fn trace(
        &self,
        id: &str,
        file: &Path,
        facts: &Facts,
        kin: &dyn Fn(&str) -> Vec<(String, PathBuf)>,
    ) -> Option<Origin> {
        let forked = born(file);
        let named = facts
            .head
            .first_uuid
            .as_deref()
            .map(kin)
            .unwrap_or_default();
        let writer = facts
            .head
            .copied_from
            .as_ref()
            .and_then(|writer| Some((writer.clone(), self.find(writer).ok()?.0)));
        let written_by = writer.as_ref().map(|(writer, _)| writer.clone());
        let mut candidates: Vec<(String, PathBuf, Option<std::time::SystemTime>)> = Vec::new();
        for (other, path) in named.into_iter().chain(writer) {
            if other == id || candidates.iter().any(|(seen, ..)| *seen == other) {
                continue;
            }
            let when = born(&path);
            let older = matches!((when, forked), (Some(when), Some(forked)) if when < forked);
            if older || written_by.as_ref() == Some(&other) {
                candidates.push((other, path, when));
            }
        }
        if candidates.is_empty() {
            return None;
        }
        candidates.sort_by_key(|(_, _, when)| *when);
        let held: Vec<(String, HashSet<String>)> = candidates
            .into_iter()
            .map(|(other, path, _)| (other, uuids(&path).into_iter().collect()))
            .collect();
        let own = leading(file, |uuid| {
            held.iter().any(|(_, theirs)| theirs.contains(uuid))
        });
        let mut best: Option<(usize, &str)> = None;
        for (other, theirs) in &held {
            let copied = own.iter().take_while(|uuid| theirs.contains(*uuid)).count();
            if copied > 0 && best.is_none_or(|(most, _)| copied > most) {
                best = Some((copied, other.as_str()));
            }
        }
        let (copied, parent) = best?;
        Some(Origin {
            parent: parent.to_owned(),
            own: own.get(copied).cloned(),
        })
    }

    /// Whether `id` was durably registered as a Steery-started session under the
    /// configuration root holding `file` (`<root>/sessions/steery/<id>`). Directory listings
    /// are cached by [`Stamp`], with an O(1) marker fallback within 2 s of directory mtime
    /// so same-tick spawns are visible immediately even on coarse-mtime filesystems.
    fn is_steery_owned(&self, id: &str, file: &Path) -> bool {
        let root = config_root(file).unwrap_or(&self.root);
        let dir = crate::registry::steery_dir(root);
        let Some(stamp) = Stamp::at(&dir) else {
            lock(&self.owned).remove(&dir);
            return false;
        };
        let mut owned = lock(&self.owned);
        let cached = match owned.get(&dir) {
            Some(kept) if kept.stamp == stamp => kept.value.contains(id),
            _ => {
                let Ok(ids) = crate::registry::steery_sessions(root) else {
                    return crate::registry::is_steery_session(root, id);
                };
                let hit = ids.contains(id);
                owned.insert(dir.clone(), Kept { stamp, value: ids });
                hit
            }
        };
        if cached {
            return true;
        }
        if stamp
            .modified()
            .elapsed()
            .is_ok_and(|age| age < std::time::Duration::from_secs(2))
            && crate::registry::is_steery_session(root, id)
        {
            if let Some(kept) = owned.get_mut(&dir) {
                kept.value.insert(id.to_owned());
            }
            return true;
        }
        false
    }

    /// What `file` says of its conversation, its head read on from where it was last read
    /// while the file only grew.
    fn facts(&self, id: &str, file: &Path) -> Option<Facts> {
        let mut open = File::open(file).ok()?;
        let meta = open.metadata().ok()?;
        let stamp = Stamp::of(&meta)?;
        let updated_at = steery_driver_common::time::system_ms(meta.modified().ok()?)?;
        let mut heads = lock(&self.heads);
        let kept = heads.remove(file).filter(|kept| {
            kept.stamp.file() == stamp.file() && kept.value.through <= stamp.length()
        });
        let changed = kept.as_ref().is_none_or(|kept| kept.stamp != stamp);
        let mut head = kept.map(|kept| kept.value).unwrap_or_default();
        if changed {
            head.read(&mut open, stamp.length()).ok()?;
            head.headless = headless(&mut open, stamp.length(), &head).ok()?;
        }
        let raw_headless = head.headless;
        let head_clone = head.clone();
        heads.insert(file.to_owned(), Kept { stamp, value: head });
        drop(heads);
        let facts = Facts {
            headless: raw_headless && !self.is_steery_owned(id, file),
            head: head_clone,
            updated_at,
            stamp,
        };
        Some(facts)
    }

    /// The sub-agents filed under a conversation, oldest first.
    fn sub_agents(&self, file: &Path) -> Vec<SubAgent> {
        let dir = file.with_extension("").join("subagents");
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        let mut kept = lock(&self.agents);
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(agent) = name
                .to_str()
                .and_then(|name| name.strip_prefix("agent-")?.strip_suffix(".jsonl"))
                .filter(|agent| agent_id(agent))
            else {
                continue;
            };
            let path = entry.path();
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(read) = Agent::kept(
                &mut kept,
                &path,
                &dir.join(format!("agent-{agent}.meta.json")),
            ) else {
                continue;
            };
            found.push(SubAgent {
                external_id: agent.to_owned(),
                lead: read.lead,
                name: read.name,
                task: read.task,
                started_at: read.started_at,
                started_by: read.started_by,
                transcripts: vec![path],
            });
        }
        found.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.external_id.cmp(&b.external_id))
        });
        found
    }

    /// Keep the `projects` folders of transcripts Claude Code's moments named.
    fn remember(&self, named: &[PathBuf]) {
        let folders = named
            .iter()
            .filter(|file| file.is_absolute() && file.extension().is_some_and(|ext| ext == "jsonl"))
            .filter_map(|file| file.parent())
            .filter(|folder| folder.file_name().is_some_and(|name| name != "subagents"))
            .filter_map(Path::parent)
            .filter(|projects| projects.file_name().is_some_and(|name| name == "projects"))
            .filter_map(|projects| projects.canonicalize().ok());
        lock(&self.named).extend(folders);
    }

    /// The folders conversations are filed in: each of `<root>/projects/*`, then each of
    /// those of the `projects` folders Claude Code's moments named, each once, with each
    /// `projects` folder kept in `listed`. A folder that is a link is never read: it could
    /// name one anywhere.
    fn folders(&self, listed: &mut Vec<PathBuf>) -> (Vec<PathBuf>, bool) {
        let raw_own = self.root.join("projects");
        // An isolated turn overlay symlinks `projects` to durable host/workspace state.
        // Canonicalize a symlinked root so transcripts keep their lasting path.
        let own = if raw_own
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            raw_own.canonicalize().unwrap_or(raw_own)
        } else {
            raw_own
        };
        let mut seen: BTreeSet<PathBuf> = own.canonicalize().into_iter().collect();
        let named: Vec<PathBuf> = lock(&self.named)
            .iter()
            .filter(|projects| seen.insert((*projects).clone()))
            .cloned()
            .collect();
        let mut complete = true;
        let mut managed = Vec::new();
        if let Some(config) = &self.workspaces {
            let (dirs, whole) =
                steery_driver_common::isolation::workspace_state_dirs(config, ".claude/projects");
            complete &= whole;
            for dir in dirs {
                if seen.insert(dir.clone()) {
                    managed.push(dir);
                }
            }
        }
        let mut folders = Vec::new();
        for projects in std::iter::once(own).chain(named).chain(managed) {
            let stamp = Stamp::at(&projects);
            match self.listing(&projects, stamp, |entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
            }) {
                Ok((entries, whole)) => {
                    folders.extend(entries.iter().cloned());
                    complete &= whole;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => complete = false,
            }
            listed.push(projects);
        }
        (folders, complete)
    }

    /// The transcripts filed in every folder, those of conversation `only` where it is
    /// given.
    fn filed(&self, only: Option<&str>) -> Filed {
        let mut listed = Vec::new();
        let (folders, mut complete) = self.folders(&mut listed);
        let mut by_id: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
        for folder in &folders {
            let stamp = Stamp::at(folder);
            // A link is never read: it could name a file anywhere.
            let Ok((files, whole)) = self.listing(folder, stamp, |entry| {
                entry.file_type().is_ok_and(|kind| kind.is_file())
                    && entry.path().extension().is_some_and(|ext| ext == "jsonl")
            }) else {
                complete = false;
                continue;
            };
            complete &= whole;
            for path in files.iter() {
                if let Some(id) = path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .filter(|id| !id.is_empty() && !id.chars().any(char::is_control))
                    .filter(|id| only.is_none_or(|only| only == *id))
                {
                    by_id.entry(id.to_owned()).or_default().push(path.clone());
                }
            }
        }
        listed.extend(folders);
        Filed {
            by_id,
            complete,
            listed,
        }
    }

    /// The entries of folder `dir` that `keep` takes, and whether every entry was read:
    /// listed again only once the folder no longer stands as `stamp`, taken before it is
    /// listed. Measured 2026-10-17 on a Mac with 118 folders holding 795 transcripts:
    /// listing them all took 12 ms, on every `held` of each conversation.
    fn listing(
        &self,
        dir: &Path,
        stamp: Option<Stamp>,
        keep: fn(&std::fs::DirEntry) -> bool,
    ) -> std::io::Result<(Arc<[PathBuf]>, bool)> {
        if let Some(stamp) = stamp
            && let Some(kept) = lock(&self.listings).get(dir)
            && kept.stamp == stamp
        {
            return Ok((kept.value.clone(), true));
        }
        let mut whole = true;
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            match entry {
                Ok(entry) if keep(&entry) => entries.push(entry.path()),
                Ok(_) => {}
                Err(_) => whole = false,
            }
        }
        let entries: Arc<[PathBuf]> = entries.into();
        if let Some(stamp) = stamp
            && whole
        {
            lock(&self.listings).insert(
                dir.to_owned(),
                Kept {
                    stamp,
                    value: entries.clone(),
                },
            );
        }
        Ok((entries, whole))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The configuration root a transcript is filed under: `<root>/projects/<folder>/<id>.jsonl`.
pub(crate) fn config_root(transcript: &Path) -> Option<&Path> {
    let projects = transcript.parent()?.parent()?;
    (projects.file_name()? == "projects").then_some(())?;
    projects.parent()
}

/// Whether `path` is a regular file, not a link to one.
fn regular(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// When a file was made: a fork's transcript is made after its parent's.
fn born(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.created().ok()
}

/// The uuids of a transcript's main-thread records, in the order they were written.
fn uuids(file: &Path) -> Vec<String> {
    named(file).collect()
}

/// The uuids of a transcript's leading main-thread records that `held` holds, and the
/// first after them it does not: the rest of the file is never read.
fn leading(file: &Path, held: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    for uuid in named(file) {
        let copied = held(&uuid);
        found.push(uuid);
        if !copied {
            break;
        }
    }
    found
}

/// The uuids of a transcript's main-thread records, read as they are asked for.
fn named(file: &Path) -> impl Iterator<Item = String> {
    #[derive(serde::Deserialize)]
    struct Named {
        uuid: Option<String>,
        #[serde(rename = "isSidechain")]
        sidechain: Option<bool>,
    }
    File::open(file)
        .into_iter()
        .flat_map(|open| BufReader::new(open).split(b'\n'))
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_slice::<Named>(&line).ok())
        .filter(|named| named.sidechain != Some(true))
        .filter_map(|named| named.uuid)
}

/// What the head of a conversation's transcript says, and how far it has been read.
#[derive(Clone, Default)]
struct Head {
    /// The offset after the last whole record read.
    through: u64,
    /// How many records were read.
    records: usize,
    /// The directory of the first record that names one.
    cwd: Option<PathBuf>,
    /// The first stamp among the opening records.
    created_at: Option<u64>,
    /// The first `entrypoint` among the opening records.
    entrypoint: Option<String>,
    /// The names its records gave it, in [`NAMES`]' order: the last of each kind.
    names: [Option<String>; NAMES.len()],
    /// What its person asked first, as one short line: its name where they gave none.
    asked: Option<String>,
    /// The uuid of its first record in the main thread among the opening records: a
    /// fork's is a record it copied from its parent, under the uuid it has there.
    first_uuid: Option<String>,
    /// The conversation that wrote its first record, where an opening record says another
    /// than itself did (`session_id` beside its own `sessionId`): what a fork copied keeps.
    copied_from: Option<String>,
    headless: bool,
}

impl Head {
    /// Read on from `through` to the last whole record before `length`. A record naming
    /// the conversation ([`NAMES`]) is looked for in every record; every other record is
    /// parsed only until the head knows how the conversation began and what was asked first.
    fn read(&mut self, open: &mut File, length: u64) -> std::io::Result<()> {
        open.seek(SeekFrom::Start(self.through))?;
        let total = length - self.through;
        let mut reader = BufReader::with_capacity(1 << 16, (&*open).take(total));
        let mut line = Vec::new();
        let start = self.through;
        loop {
            let kind = capped(&mut reader, &mut line, HEAD_RECORD)?;
            if matches!(kind, Line::Partial) {
                return Ok(());
            }
            self.through = start + consumed(&reader, total);
            self.records += 1;
            if !matches!(kind, Line::Whole) {
                continue;
            }
            if let Some(which) = NAMES.iter().position(|(opens, _)| line.starts_with(opens)) {
                if let Some(named) = serde_json::from_slice::<Value>(&line)
                    .ok()
                    .and_then(|record| text(&record, NAMES[which].1).and_then(clean))
                {
                    self.names[which] = Some(named);
                }
                continue;
            }
            let opening = self.records <= OPENING;
            if !opening && self.cwd.is_some() && self.asked.is_some() {
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if opening {
                if self.created_at.is_none() {
                    self.created_at = text(&record, "timestamp").and_then(millis);
                }
                if self.entrypoint.is_none() {
                    self.entrypoint = text(&record, "entrypoint").map(str::to_owned);
                }
                if self.first_uuid.is_none()
                    && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
                {
                    self.first_uuid = text(&record, "uuid").map(str::to_owned);
                }
                if self.copied_from.is_none()
                    && let (Some(by), Some(own)) =
                        (text(&record, "session_id"), text(&record, "sessionId"))
                    && by != own
                {
                    self.copied_from = Some(by.to_owned());
                }
            }
            if self.cwd.is_none() {
                self.cwd = text(&record, "cwd")
                    .filter(|cwd| cwd.starts_with('/') && !cwd.chars().any(char::is_control))
                    .map(PathBuf::from);
            }
            if self.asked.is_none()
                && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
                && let Some(said) = events::instruction(&record)
            {
                self.asked = asked(&said);
            }
        }
    }

    /// The name Claude Code shows for the conversation: the first kind of [`NAMES`] it
    /// was given.
    fn title(&self) -> Option<String> {
        self.names.iter().find_map(Clone::clone)
    }
}

/// Whether a program started the conversation and no person carried it on: the newest
/// `entrypoint` near its end says `sdk-cli`, or, where none there says any, the first. A
/// transcript that names none is a person's: hiding their conversation is the worse
/// mistake.
fn headless(open: &mut File, length: u64, head: &Head) -> std::io::Result<bool> {
    let start = first_whole(open, length.saturating_sub(ENTRYPOINT_TAIL), length)?;
    open.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new((&*open).take(length - start));
    let mut line = Vec::new();
    let mut newest = None;
    loop {
        match capped(&mut reader, &mut line, RECORD)? {
            Line::Partial => break,
            Line::Long => {}
            Line::Whole => {
                if let Ok(record) = serde_json::from_slice::<Value>(&line)
                    && let Some(entrypoint) = text(&record, "entrypoint")
                {
                    newest = Some(entrypoint.to_owned());
                }
            }
        }
    }
    Ok(newest.as_deref().or(head.entrypoint.as_deref()) == Some(HEADLESS))
}

/// What a person asked for, as one short line: the first line of their words that is
/// not markup, cut at a word, short enough to read on a phone. A block of markup someone
/// put before their words (Steery's `<steery kind="context">`, a command's tags) is
/// skipped whole, through the line that closes it, and so is the line naming the delivery
/// the words carry (PROTOCOL.md §3.3), which is no word of theirs.
fn asked(said: &str) -> Option<String> {
    const MOST: usize = 72;
    let lines: Vec<&str> = said.lines().map(str::trim).collect();
    let mut at = 0;
    let first = loop {
        let line = *lines.get(at)?;
        at += 1;
        if line.starts_with('<') {
            if let Some(name) = element(line) {
                let close = format!("</{name}>");
                if !line.contains(&close)
                    && let Some(through) = lines[at..].iter().position(|line| line.contains(&close))
                {
                    at += through + 1;
                }
            }
            continue;
        }
        if line.len() > 2
            && !line.starts_with('#')
            && !line.starts_with("```")
            && !line.contains(DELIVERED)
        {
            break line;
        }
    }
    .trim_start_matches(['-', '*', '>', ' '])
    .trim();
    let mut line = String::new();
    for word in first.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > MOST {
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

/// The name of the element a line of markup opens: `steery` for `<steery kind="context">`;
/// none for a closing tag, a comment, or one that closes where it opens (`<br/>`).
fn element(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('<')?;
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')))
        .unwrap_or(rest.len());
    let name = &rest[..end];
    (name.starts_with(|c: char| c.is_ascii_alphabetic()) && !line.ends_with("/>")).then_some(name)
}

/// A title as a person reads it: trimmed, one short line, and none where Claude Code wrote
/// anything else.
fn clean(title: &str) -> Option<String> {
    let title = title.trim();
    (!title.is_empty() && title.chars().count() <= 120 && !title.chars().any(char::is_control))
        .then(|| title.to_owned())
}

/// What a sub-agent's transcript and the record beside it say of it.
#[derive(Clone)]
struct Agent {
    /// The record beside the transcript, as it stood when this was read.
    meta: Option<Stamp>,
    name: Option<String>,
    task: Option<String>,
    started_at: Option<u64>,
    started_by: Option<String>,
    /// The sub-agent that started it (`parentAgentId`); none where the conversation's own
    /// agent did.
    lead: Option<String>,
}

impl Agent {
    /// What `file` and its `meta` say, read again only once either changed.
    fn kept(kept: &mut HashMap<PathBuf, Kept<Agent>>, file: &Path, meta: &Path) -> Option<Agent> {
        let stamp = Stamp::of(&std::fs::metadata(file).ok()?)?;
        let beside = std::fs::symlink_metadata(meta)
            .ok()
            .filter(Metadata::is_file)
            .and_then(|meta| Stamp::of(&meta));
        if let Some(read) = kept
            .get(file)
            .filter(|read| read.stamp == stamp && read.value.meta == beside)
        {
            return Some(read.value.clone());
        }
        let meta: Value = beside
            .and_then(|_| std::fs::read(meta).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(Value::Null);
        let opening = opening(file);
        let first_line = |said: &str| said.lines().map(one_line).find(|line| !line.is_empty());
        let agent = Agent {
            meta: beside,
            name: text(&meta, "agentType")
                .map(one_line)
                .filter(|name| !name.is_empty()),
            task: text(&meta, "description").and_then(first_line).or_else(|| {
                opening
                    .iter()
                    .find_map(events::instruction)
                    .as_deref()
                    .and_then(first_line)
            }),
            started_at: opening
                .iter()
                .find_map(|record| text(record, "timestamp").and_then(millis)),
            started_by: text(&meta, "toolUseId").map(str::to_owned),
            lead: text(&meta, "parentAgentId")
                .filter(|lead| agent_id(lead))
                .map(str::to_owned),
        };
        kept.insert(
            file.to_owned(),
            Kept {
                stamp,
                value: agent.clone(),
            },
        );
        Some(agent)
    }
}

/// The first [`AGENT_OPENING`] records of a transcript, each read at most
/// [`HEAD_RECORD`] bytes.
fn opening(file: &Path) -> Vec<Value> {
    let Ok(open) = File::open(file) else {
        return Vec::new();
    };
    let mut reader = BufReader::new(open);
    let mut line = Vec::new();
    let mut out = Vec::new();
    for _ in 0..AGENT_OPENING {
        match capped(&mut reader, &mut line, HEAD_RECORD) {
            Ok(Line::Whole) => out.extend(serde_json::from_slice(&line).ok()),
            Ok(Line::Long) => {}
            Ok(Line::Partial) | Err(_) => break,
        }
    }
    out
}

/// What a cursor's `mark` keeps: where the turn stood. Its cursors are
/// `2.<device>.<inode>.<tip>.<at>.<aside>.<turn>` (`steery_driver_common::tree::Cursor`).
const CURSOR: &str = "2";

fn turn_mark(turn: Turn) -> u64 {
    match turn {
        Turn::Closed => 0,
        Turn::Open => 1,
        Turn::Unknown => 2,
    }
}

fn parse_cursor(cursor: &str) -> Result<Cursor, Error> {
    Cursor::parse(CURSOR, cursor)
        .filter(|cursor| cursor.mark <= 2)
        .ok_or_else(|| Error::invalid(format!("this driver did not give the cursor `{cursor}`")))
}

/// The events of a transcript's path after `cursor`, or of its records within `tail`
/// bytes of its end (`Walk::read`). Once the path is read to its end, the records off it
/// written since the last read follow: the results of calls made together ([`batched`])
/// as the conversation's own, and every other record as what it spent alone, its
/// `tokens`: a branch a rewind left behind still spent them.
///
/// An error Claude Code wrote at the end of what was read may be one it gets past, so it
/// is held back, with everything after it, until the transcript stood still for
/// [`events::SETTLE`] (`stamp` says when it last changed) — else a batch that read
/// nothing else would never move on. The answer says whether it held anything back: such
/// a read is decided by time, and says the same again only once the time has passed.
fn read_from(
    trees: &Trees<Records>,
    file: &Path,
    reading: &Reading,
    stamp: Option<Stamp>,
    cursor: Option<&str>,
    tail: Option<u64>,
) -> Result<(Events, bool), Error> {
    let given = cursor.map(parse_cursor).transpose()?;
    let still = stamp.is_some_and(still);
    trees
        .walk(file, Records { own: reading.own }, |walk| {
            let path = walk.tree.path()?;
            let read = walk.read(&path, given.as_ref(), tail)?;
            let turn = match read.mark {
                Some(1) => Turn::Open,
                Some(2) => Turn::Unknown,
                Some(_) => Turn::Closed,
                None if read.from == 0 => Turn::Closed,
                None => Turn::Unknown,
            };
            let walked = read.records.len();
            let mut records = read.records;
            let mut spent = Vec::new();
            let mut places = None;
            for record in read.aside {
                let Some(value) = &record.value else { continue };
                let places = places.get_or_insert_with(|| {
                    path.iter()
                        .enumerate()
                        .map(|(place, node)| (*node, place))
                        .collect::<HashMap<u32, usize>>()
                });
                if batched(&walk, &path, places, value)? {
                    records.push(record);
                } else {
                    spent.extend(events::spent(value));
                }
            }
            let end = if read.rest || !still {
                events::End::Open
            } else {
                events::End::Still
            };
            let mut said = events::read(reading, &records, turn, end);
            // A batch that held back everything it read would never move on: what it held
            // stands.
            if read.rest && said.consumed == 0 {
                said = events::read(reading, &records, turn, events::End::Forced);
            }
            // The results of calls made together are read beside the path's own records,
            // after them: what a read consumed of the path is never more than it held.
            let consumed = said.consumed.min(walked);
            let held = consumed < walked;
            // While anything is held back, the records off the path are read again with
            // it: each is given under the same id, and folded once.
            let through = if held {
                given.as_ref().map_or(0, |given| given.aside)
            } else {
                read.through
            };
            said.events.extend(spent);
            Ok((
                Events {
                    cursor: walk
                        .cursor(&path, read.from + consumed, through, turn_mark(said.turn))
                        .said(CURSOR),
                    events: said.events,
                    more: read.more,
                    reset: read.reset,
                    whole: read.from == 0,
                    after: None,
                },
                held,
            ))
        })
        .map_err(steery_driver_common::outcome::unclassified)
}

/// Whether the transcript stamped `stamp` stood still for [`events::SETTLE`].
fn still(stamp: Stamp) -> bool {
    std::time::SystemTime::now()
        .duration_since(stamp.modified())
        .is_ok_and(|still| still >= events::SETTLE)
}

/// Whether `record`, off `path`, holds the results of calls made together. Claude Code
/// writes a response one block a record, each the parent of the next, and files a call's
/// result under the record of its call (Claude Code 2.1.312): of calls made together, the
/// path runs through the last one's result alone. Claude Code sends every result back to
/// the model, so each is the conversation's: a record of results whose parent lies on the
/// path, followed there by a record of the same response. A branch a rewind leaves behind
/// starts at a prompt, never inside a response. `places` is each path record's place on it.
fn batched(
    walk: &Walk<'_>,
    path: &[u32],
    places: &HashMap<u32, usize>,
    record: &Value,
) -> Result<bool, String> {
    if !events::returns(record) {
        return Ok(false);
    }
    let Some((parent, next)) = text(record, "parentUuid")
        .and_then(|parent| walk.named(parent))
        .and_then(|parent| Some((parent, *path.get(places.get(&parent)? + 1)?)))
    else {
        return Ok(false);
    };
    let response = |node: u32| -> Result<Option<String>, String> {
        let record = walk.record(walk.tree.node(node))?;
        Ok(record
            .value
            .as_ref()
            .and_then(events::response)
            .map(str::to_owned))
    };
    Ok(match (response(parent)?, response(next)?) {
        (Some(parent), Some(next)) => parent == next,
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use steery_sdk::refusal::Word;
    use steery_sdk::wire::harness::{Event, Voice};

    use super::*;

    /// A configuration root of its own for one test.
    fn scratch() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "steery-cc-transcripts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("projects")).unwrap();
        root
    }

    fn write(file: &Path, records: &[Value]) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text: String = records.iter().map(|record| format!("{record}\n")).collect();
        std::fs::write(file, text).unwrap();
    }

    fn listed(store: &Store) -> Listed {
        store.list(List::default())
    }

    fn refused(error: Error) -> Word {
        match error {
            Error::Refused(outcome) => outcome.word,
            other => panic!("{other:?}"),
        }
    }

    fn reading(store: &Store, id: &str, cursor: Option<&str>, tail: Option<u64>) -> Events {
        store
            .read(Read {
                external_id: id.to_owned(),
                sub_agent: None,
                cursor: cursor.map(str::to_owned),
                tail,
            })
            .unwrap()
    }

    /// An error at the end of a transcript still being written is held back: the read says
    /// the turn began and nothing of its end, and its cursor stands before the error, so
    /// the retry Claude Code may write after it is read in its place. Once the transcript
    /// stood still for [`events::SETTLE`], the same read ends the turn as failed.
    #[test]
    fn an_error_at_the_end_of_a_transcript_waits_for_what_follows_it() {
        let root = scratch();
        let id = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let file = root
            .join("projects/-private-tmp")
            .join(format!("{id}.jsonl"));
        write(
            &file,
            &[
                json!({"uuid":"u1","parentUuid":null,"type":"user","cwd":"/private/tmp","entrypoint":"cli","origin":{"kind":"human"},"timestamp":"2026-10-31T09:00:00.000Z","message":{"role":"user","content":"Patch the guard"}}),
                json!({"uuid":"a1","parentUuid":"u1","type":"assistant","timestamp":"2026-10-31T09:00:04.000Z","isApiErrorMessage":true,"error":"rate_limit","apiErrorStatus":429,"apiErrorIsTransient":true,
                    "message":{"id":"m1","model":"<synthetic>","role":"assistant","stop_reason":"stop_sequence","content":[{"type":"text","text":"API Error: Server is temporarily limiting requests (not your usage limit)"}]}}),
            ],
        );
        let store = Store::new(root.clone());
        let turns = |events: &[Event]| -> Vec<String> {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::TurnBegan { .. } => Some("began".to_owned()),
                    Event::TurnEnded { state, .. } => Some(format!("{state:?}")),
                    _ => None,
                })
                .collect()
        };
        let waiting = reading(&store, id, None, None);
        assert_eq!(
            turns(&waiting.events),
            ["began"],
            "an error a retry may answer is no turn end yet"
        );
        // Read again from that cursor: still nothing, and nothing remembered of it.
        let again = reading(&store, id, Some(&waiting.cursor), None);
        assert!(again.events.is_empty() && again.cursor == waiting.cursor);
        // The transcript stood still: the error is what ended the turn.
        let old = std::time::SystemTime::now() - events::SETTLE - std::time::Duration::from_secs(1);
        let open = File::options().write(true).open(&file).unwrap();
        open.set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
        let settled = Store::new(root.clone());
        let failed = reading(&settled, id, Some(&waiting.cursor), None);
        assert_eq!(turns(&failed.events), ["Failed"]);
        assert!(matches!(
            failed.events.last(),
            Some(Event::TurnEnded { failure: Some(failure), .. })
                if failure.kind == steery_sdk::wire::harness::FailureKind::RateLimit
        ));
        assert_ne!(failed.cursor, waiting.cursor, "the error was read now");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A conversation nobody named is named by what its person asked first, never by the
    /// call's result in front of it nor the block Steery put before their words; a name
    /// Claude Code shows outranks that, in Claude Code's order (the runtime's
    /// `a_claude_code_conversation_is_named_by_what_its_person_asked_first`).
    #[test]
    fn a_conversation_is_named_by_what_its_person_asked_first() {
        let root = scratch();
        let project = root.join("projects/-private-tmp");
        let result = json!({"type":"user","cwd":"/private/tmp","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"total 320"}]}});
        let turn = json!({"type":"user","cwd":"/private/tmp","message":{"role":"user","content":"count the tools whose name contains steery"}});
        // As Claude Code writes it, `type` first: `json!` would put `customTitle` first.
        let titled = r#"{"type":"custom-title","customTitle":"the name its person typed"}"#;
        write(
            &project.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl"),
            &[result, turn.clone()],
        );
        std::fs::write(
            project.join("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb.jsonl"),
            format!("{turn}\n{titled}\n"),
        )
        .unwrap();
        let store = Store::new(root.clone());
        let named = |id: &str| store.session(id).unwrap();
        let read = named("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa");
        assert_eq!(
            read.title.as_deref(),
            Some("count the tools whose name contains steery"),
            "the first thing the person said, not the tool result in front of it"
        );
        assert_eq!(read.cwd.as_deref(), Some(Path::new("/private/tmp")));
        assert_eq!(
            named("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
                .title
                .as_deref(),
            Some("the name its person typed"),
            "a name somebody chose outranks one read off their opening sentence"
        );
        // A name given later is read on from where the head was read.
        let file = project.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl");
        let mut more = std::fs::read_to_string(&file).unwrap();
        more.push_str("{\"type\":\"custom-title\",\"customTitle\":\"renamed\"}\n");
        std::fs::write(&file, more).unwrap();
        assert_eq!(
            named("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
                .title
                .as_deref(),
            Some("renamed")
        );
        // Steered: Steery's context goes in before the person's words, and is no name.
        let steered = json!({"type":"user","cwd":"/private/tmp","message":{"role":"user","content":"<steery kind=\"context\">\nCritical: your person never sees this session's transcript.\nThese words start work.\n</steery>\nmake the build pass on main"}});
        let file = project.join("cccccccc-cccc-4ccc-8ccc-cccccccccccc.jsonl");
        write(&file, &[steered]);
        let title = |more: &str| {
            let mut grown = std::fs::read_to_string(&file).unwrap();
            grown.push_str(more);
            std::fs::write(&file, grown).unwrap();
            named("cccccccc-cccc-4ccc-8ccc-cccccccccccc").title
        };
        assert_eq!(title("").as_deref(), Some("make the build pass on main"));
        assert_eq!(
            title("{\"type\":\"ai-title\",\"aiTitle\":\"Main build fix\"}\n").as_deref(),
            Some("Main build fix"),
            "the title Claude Code wrote for it outranks the opening sentence"
        );
        assert_eq!(
            title(concat!(
                "{\"type\":\"custom-title\",\"customTitle\":\"build\"}\n",
                "{\"type\":\"ai-title\",\"aiTitle\":\"Main build fix, again\"}\n"
            ))
            .as_deref(),
            Some("build"),
            "a title its person gave outranks Claude Code's, whichever came last"
        );
        assert_eq!(
            title("{\"type\":\"agent-name\",\"agentName\":\"build-fixer\"}\n").as_deref(),
            Some("build-fixer"),
            "the session's name outranks every title, as Claude Code shows it"
        );
        // Thrown: Steery's blocks, then the line naming the delivery, which is no name.
        let thrown = json!({"type":"user","cwd":"/private/tmp","message":{"role":"user","content":"<steery kind=\"context\">\nThese words start work.\n</steery>\n<steery kind=\"throw\" id=\"t1\">\nrun the build\n</steery>\nDelivery reference: steery-delivery:landing.l1\nthen ship it"}});
        let file = project.join("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee.jsonl");
        write(&file, &[thrown]);
        assert_eq!(
            named("eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee")
                .title
                .as_deref(),
            Some("then ship it")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A run a program started is no conversation, and is said excluded so it is not read
    /// as gone; one somebody carried on is a conversation; a second transcript under its
    /// name a person may be in keeps it from being excluded (the runtime's
    /// `old_sdk_exclusions_yield_to_adopted_or_uncertain_transcripts`).
    #[test]
    fn a_headless_run_is_excluded_until_a_person_is_in_it() {
        let root = scratch();
        let id = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        let file = root.join(format!("projects/first/{id}.jsonl"));
        let sdk = json!({"type":"user","entrypoint":"sdk-cli","cwd":"/private/tmp","message":{"role":"user"}});
        write(&file, std::slice::from_ref(&sdk));
        let store = Store::new(root.clone());
        let old = listed(&store);
        assert_eq!(old.excluded, [id]);
        assert!(old.sessions.is_empty());
        assert_eq!(refused(store.session(id).unwrap_err()), Word::Gone);

        let uncertain = root.join(format!("projects/second/{id}.jsonl"));
        write(&uncertain, &[json!({"type":"user"})]);
        let both = listed(&store);
        assert!(
            both.excluded.is_empty(),
            "an uncertain transcript prevents exclusion"
        );
        assert_eq!(
            both.sessions[0].transcripts,
            std::slice::from_ref(&uncertain)
        );
        std::fs::remove_file(uncertain).unwrap();

        write(
            &file,
            &[
                sdk,
                json!({"type":"user","entrypoint":"cli","cwd":"/private/tmp","message":{"role":"user"}}),
            ],
        );
        let adopted = listed(&store);
        assert!(adopted.excluded.is_empty());
        assert_eq!(adopted.sessions[0].external_id, id);
        std::fs::remove_file(&file).unwrap();
        let gone = listed(&store);
        assert!(
            gone.excluded.is_empty() && gone.sessions.is_empty(),
            "a missing file is no exclusion"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Only a transcript whose newest records still say `sdk-cli` is a headless run, however
    /// far back a person carried it on (the runtime's
    /// `a_headless_run_somebody_carried_on_is_a_conversation`).
    #[test]
    fn a_headless_run_somebody_carried_on_is_a_conversation() {
        let root = scratch();
        let id = "924cbccb-f5da-4e35-9c2e-d6630e3ce407";
        let file = root.join(format!("projects/-private-tmp/{id}.jsonl"));
        let headless = json!({"type":"user","entrypoint":"sdk-cli","cwd":"/private/tmp","message":{"role":"user"}});
        let carried = json!({"type":"user","entrypoint":"cli","cwd":"/private/tmp","message":{"role":"user"}});
        let filler = json!({"type":"assistant","message":{"content":"x".repeat(2000)}});
        write(&file, &[headless.clone(), headless.clone()]);
        let store = Store::new(root.clone());
        assert!(
            store.facts(id, &file).unwrap().headless,
            "a run a program started"
        );
        let mut later = vec![headless.clone(), headless];
        later.extend(std::iter::repeat_n(filler.clone(), 200));
        later.extend([carried, filler]);
        write(&file, &later);
        assert!(
            !store.facts(id, &file).unwrap().headless,
            "carried on by a session that says cli"
        );
        assert_eq!(store.session(id).unwrap().external_id, id);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A kept Claude Code door runs `claude -p --input-format stream-json`, which writes
    /// `entrypoint: sdk-cli` into every record. Durable registration under
    /// `<root>/sessions/steery/<id>` is the single authoritative ownership rule for
    /// `sessions/list`, `sessions/locate`, `sessions/read`, `transcript`, and `receipt/*`,
    /// regardless of whether the transcript carries a `steery-delivery:` marker, exceeds
    /// `HEAD_RECORD` (64 KiB), or has > `ENTRYPOINT_TAIL` of trailing records. Unregistered
    /// `sdk-cli` transcripts stay excluded everywhere (even if their text mentions
    /// `steery-delivery:`).
    #[test]
    fn a_registered_steery_sdk_cli_session_is_not_headless() {
        let root = scratch();
        let steery_id = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";
        let steery_file = root.join(format!("projects/-private-tmp/{steery_id}.jsonl"));
        let oversized_id = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
        let oversized_file = root.join(format!("projects/-private-tmp/{oversized_id}.jsonl"));
        let foreign_id = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        let foreign_file = root.join(format!("projects/-private-tmp/{foreign_id}.jsonl"));

        // Registered Steery kept-door session with NO steery-delivery: marker.
        crate::registry::register_steery_session(&root, steery_id).unwrap();
        write(
            &steery_file,
            &[json!({
                "type": "user",
                "uuid": "u1",
                "entrypoint": "sdk-cli",
                "cwd": "/private/tmp",
                "message": {"role": "user", "content": "Hello without delivery marker"}
            })],
        );

        // Registered Steery session whose prompt exceeds HEAD_RECORD (64 KiB) and has
        // > ENTRYPOINT_TAIL (256 KiB) of trailing sdk-cli output.
        crate::registry::register_steery_session(&root, oversized_id).unwrap();
        let big_prompt = "p".repeat(HEAD_RECORD + 1024);
        let mut oversized_records = vec![json!({
            "type": "user",
            "uuid": "u-big",
            "entrypoint": "sdk-cli",
            "cwd": "/private/tmp",
            "message": {"role": "user", "content": big_prompt}
        })];
        let filler = "x".repeat(4096);
        for i in 0..80 {
            oversized_records.push(json!({
                "type": "assistant",
                "uuid": format!("a-{i}"),
                "entrypoint": "sdk-cli",
                "cwd": "/private/tmp",
                "message": {"role": "assistant", "content": [{"type": "text", "text": filler}]}
            }));
        }
        write(&oversized_file, &oversized_records);

        // Unregistered external sdk-cli run stays excluded even if text mentions steery-delivery:.
        write(
            &foreign_file,
            &[json!({
                "type": "user",
                "uuid": "u2",
                "entrypoint": "sdk-cli",
                "cwd": "/private/tmp",
                "message": {
                    "role": "user",
                    "content": "Unrelated run quoting steery-delivery:landing.fake"
                }
            })],
        );

        let store = Store::new(root.clone());
        let listed_now = listed(&store);
        let mut listed_ids: Vec<&str> = listed_now
            .sessions
            .iter()
            .map(|s| s.external_id.as_str())
            .collect();
        listed_ids.sort();
        assert_eq!(listed_ids, [oversized_id, steery_id]);
        assert_eq!(listed_now.excluded, [foreign_id]);
        assert_eq!(store.session(steery_id).unwrap().external_id, steery_id);
        assert_eq!(store.transcript(steery_id).unwrap(), steery_file);
        assert_eq!(store.session(oversized_id).unwrap().external_id, oversized_id);
        assert_eq!(store.transcript(oversized_id).unwrap(), oversized_file);
        assert_eq!(refused(store.session(foreign_id).unwrap_err()), Word::Gone);
        assert_eq!(
            refused(store.transcript(foreign_id).unwrap_err()),
            Word::Gone
        );

        // Registering an already-cached sdk-cli session flips it to owned immediately
        // without needing the transcript file itself to change.
        crate::registry::register_steery_session(&root, foreign_id).unwrap();
        assert_eq!(store.transcript(foreign_id).unwrap(), foreign_file);
        assert_eq!(store.session(foreign_id).unwrap().external_id, foreign_id);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Workspace-state Claude sessions (`<config>/session-state/<ws>/.claude/`) resolve
    /// Steery ownership from their own workspace root's `sessions/steery/` directory.
    #[test]
    fn workspace_state_steery_sdk_cli_session_uses_workspace_ownership_dir() {
        let root = scratch();
        let host_root = root.join("host-claude");
        let config = root.join("steery-config");
        let ws_root = config.join("session-state/00000000-0000-4000-8000-000000000001/.claude");
        let id = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
        let file = ws_root.join(format!("projects/-private-tmp/{id}.jsonl"));
        write(
            &file,
            &[json!({
                "type": "user",
                "uuid": "u1",
                "entrypoint": "sdk-cli",
                "cwd": "/private/tmp",
                "message": {"role": "user", "content": "Workspace kept door turn"}
            })],
        );
        let store = Store::new(host_root).with_workspaces(&config);
        assert_eq!(listed(&store).excluded, [id]);
        assert_eq!(refused(store.transcript(id).unwrap_err()), Word::Gone);

        crate::registry::register_steery_session(&ws_root, id).unwrap();
        let after = listed(&store);
        assert!(after.excluded.is_empty());
        assert_eq!(after.sessions.len(), 1);
        assert_eq!(after.sessions[0].external_id, id);
        assert_eq!(
            store.transcript(id).unwrap().canonicalize().unwrap(),
            file.canonicalize().unwrap()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An id is data a caller supplied: anything not exactly a conversation's own name
    /// selects nothing, and a sub-agent's name is no conversation's (the runtime's
    /// `an_identifier_that_names_no_conversation_finds_nothing`).
    #[test]
    fn an_identifier_that_names_no_conversation_finds_nothing() {
        let root = scratch();
        let id = "11111111-1111-4111-8111-111111111111";
        write(
            &root.join(format!("projects/-private-tmp/{id}.jsonl")),
            &[json!({"type":"user"})],
        );
        write(
            &root.join(format!(
                "projects/-private-tmp/{id}/subagents/agent-a1b2.jsonl"
            )),
            &[json!({"type":"user","isSidechain":true})],
        );
        let store = Store::new(root.clone());
        for attempt in [
            "",
            "..",
            "../../../../etc/passwd",
            "-private-tmp/11111111-1111-4111-8111-111111111111",
            "11111111-1111-4111-8111-111111111111.jsonl",
            "11111111-1111-4111-8111-11111111111",
            "a1b2",
            "agent-a1b2",
        ] {
            assert_eq!(
                refused(store.session(attempt).unwrap_err()),
                Word::Gone,
                "{attempt:?} named a conversation"
            );
        }
        assert_eq!(
            listed(&store).sessions.len(),
            1,
            "a sub-agent is no conversation"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Two transcripts answering to one name are refused, and the listing says it is not
    /// complete (the runtime's `two_transcripts_with_one_name_are_refused`).
    #[test]
    fn two_transcripts_with_one_name_are_refused() {
        let root = scratch();
        let id = "44444444-4444-4444-8444-444444444444";
        for folder in ["-private-tmp", "-private-tmp-elsewhere"] {
            write(
                &root.join(format!("projects/{folder}/{id}.jsonl")),
                &[json!({"type":"user"})],
            );
        }
        let store = Store::new(root.clone());
        assert_eq!(refused(store.session(id).unwrap_err()), Word::Unclassified);
        let listing = listed(&store);
        assert!(listing.sessions.is_empty() && !listing.complete);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A link planted where Claude Code files its conversations, a folder or a transcript,
    /// is never read (the runtime's `a_transcript_reached_by_leaving_its_harness_is_refused`).
    #[test]
    fn a_transcript_reached_by_a_link_is_never_read() {
        let root = scratch();
        let outside = root.join("outside/-private-tmp");
        write(
            &outside.join("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa.jsonl"),
            &[json!({})],
        );
        std::os::unix::fs::symlink(root.join("outside"), root.join("projects/linked")).unwrap();
        let elsewhere = root.join("somewhere-else.jsonl");
        std::fs::write(&elsewhere, "{}\n").unwrap();
        std::fs::create_dir_all(root.join("projects/-private-tmp")).unwrap();
        std::os::unix::fs::symlink(
            &elsewhere,
            root.join("projects/-private-tmp/bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb.jsonl"),
        )
        .unwrap();
        let store = Store::new(root.clone());
        for id in [
            "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
            "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
        ] {
            assert_eq!(
                refused(store.session(id).unwrap_err()),
                Word::Gone,
                "{id}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A conversation says how it began and where: its first stamp, and that the Claude app
    /// started it (`entrypoint` `claude-desktop`); its sub-agents are filed under it, each
    /// named by the record beside it, and read by their own transcript (the runtime's
    /// `every_harness_reports_its_sub_agents_in_one_shape`, `born_in_app` and
    /// `claude_and_codex_sub_agents_are_their_leads`). A fork made from it later opens with
    /// its records under their own uuids, as Claude Code 2.1.310's `--fork-session` copies
    /// them: its parent is the conversation, and its history up to its own first record
    /// is the parent's.
    #[test]
    fn a_conversation_says_how_it_began_and_who_works_in_it() {
        let root = scratch();
        let lead = "44444444-4444-4444-8444-444444444444";
        let folder = root.join("projects/-private-tmp");
        write(
            &folder.join(format!("{lead}.jsonl")),
            &[
                json!({"type":"queue-operation","operation":"enqueue"}),
                json!({"type":"user","uuid":"u1","timestamp":"2026-09-26T10:00:00Z","entrypoint":"claude-desktop","cwd":"/private/tmp","origin":{"kind":"human"},"message":{"role":"user","content":"hi there"}}),
            ],
        );
        write(
            &folder.join(format!("{lead}/subagents/agent-a1b2.jsonl")),
            &[
                json!({"type":"user","isSidechain":true,"agentId":"a1b2","timestamp":"2026-09-26T10:00:10Z","message":{"role":"user","content":"Map the topology"}}),
            ],
        );
        std::fs::write(
            folder.join(format!("{lead}/subagents/agent-a1b2.meta.json")),
            r#"{"agentType":"general-purpose","description":"Explore edge topology","toolUseId":"toolu_1","spawnDepth":1}"#,
        )
        .unwrap();
        write(
            &folder.join(format!("{lead}/subagents/agent-c3d4.jsonl")),
            &[
                json!({"type":"user","isSidechain":true,"timestamp":"2026-09-26T10:00:20Z","message":{"role":"user","content":"\nCheck the docs\nthoroughly"}}),
            ],
        );
        // Started by sub-agent a1b2, as Claude Code 2.1 files a nested one.
        std::fs::write(
            folder.join(format!("{lead}/subagents/agent-c3d4.meta.json")),
            r#"{"agentType":"Explore","parentAgentId":"a1b2","spawnDepth":2}"#,
        )
        .unwrap();
        let store = Store::new(root.clone());
        let session = store.session(lead).unwrap();
        assert!(session.app, "started in the Claude app");
        assert_eq!(session.created_at, Some(1_790_416_800_000));
        assert_eq!(session.title.as_deref(), Some("hi there"));
        assert_eq!(
            session.sub_agents,
            [
                SubAgent {
                    external_id: "a1b2".into(),
                    lead: None,
                    name: Some("general-purpose".into()),
                    task: Some("Explore edge topology".into()),
                    started_at: Some(1_790_416_810_000),
                    started_by: Some("toolu_1".into()),
                    transcripts: vec![folder.join(format!("{lead}/subagents/agent-a1b2.jsonl"))],
                },
                SubAgent {
                    external_id: "c3d4".into(),
                    lead: Some("a1b2".into()),
                    name: Some("Explore".into()),
                    task: Some("Check the docs".into()),
                    started_at: Some(1_790_416_820_000),
                    started_by: None,
                    transcripts: vec![folder.join(format!("{lead}/subagents/agent-c3d4.jsonl"))],
                },
            ]
        );
        let sub = |agent: &str| {
            store.read(Read {
                external_id: lead.to_owned(),
                sub_agent: Some(agent.to_owned()),
                cursor: None,
                tail: None,
            })
        };
        assert!(matches!(
            sub("a1b2").unwrap().events.first(),
            Some(Event::TurnBegan { .. })
        ));
        for missing in ["e5f6", "../x", ""] {
            assert_eq!(
                refused(sub(missing).unwrap_err()),
                Word::Gone,
                "{missing:?}"
            );
        }
        assert_eq!(session.parent, None, "the conversation forked is no fork");
        // Made later than its parent, as a fork always is.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let fork = "55555555-5555-4555-8555-555555555555";
        write(
            &folder.join(format!("{fork}.jsonl")),
            &[
                json!({"type":"user","uuid":"u1","sessionId":fork,"timestamp":"2026-09-26T10:00:00Z","entrypoint":"claude-desktop","cwd":"/private/tmp","origin":{"kind":"human"},"message":{"role":"user","content":"hi there"}}),
                json!({"type":"user","uuid":"f1","parentUuid":"u1","sessionId":fork,"timestamp":"2026-09-26T11:00:00Z","origin":{"kind":"human"},"message":{"role":"user","content":"and now"}}),
            ],
        );
        let listed = listed(&store);
        let parent = |id: &str| {
            listed
                .sessions
                .iter()
                .find(|session| session.external_id == id)
                .map(|session| session.parent.clone())
        };
        assert_eq!(parent(fork), Some(Some(lead.to_owned())));
        assert_eq!(parent(lead), Some(None));
        assert_eq!(store.session(fork).unwrap().parent.as_deref(), Some(lead));
        // Its start names its parent; a start that forks nothing, none.
        let started = |id: &str, source: &str| {
            crate::hooks::read(
                &store,
                steery_sdk::wire::harness::HookRead {
                    event: "SessionStart".into(),
                    document: json!({"session_id": id, "source": source}).to_string(),
                    env: Default::default(),
                },
            )
            .unwrap()
            .moment
            .expect("a start")
            .forked_from
        };
        assert_eq!(started(fork, "fork").as_deref(), Some(lead));
        assert_eq!(started(lead, "startup"), None);
        let events = reading(&store, fork, None, None).events;
        let at = |wanted: &dyn Fn(&Event) -> bool| events.iter().position(wanted);
        let said =
            |words: &str| at(&|event| matches!(event, Event::Words { text, .. } if text == words));
        let forked = at(
            &|event| matches!(event, Event::Fork { parent, at } if parent == lead && *at == 1_790_420_400_000),
        );
        assert!(
            said("hi there") < forked && forked < said("and now"),
            "{events:?}"
        );
        assert!(forked.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A transcript a moment named under another configuration root is read with every
    /// conversation filed beside it.
    #[test]
    fn a_transcript_a_moment_named_elsewhere_is_listed() {
        let root = scratch();
        let other = scratch();
        let file = other.join("projects/-w/77777777-7777-4777-8777-777777777777.jsonl");
        write(&file, &[json!({"type":"user","cwd":"/w"})]);
        write(
            &other.join("projects/-v/88888888-8888-4888-8888-888888888888.jsonl"),
            &[json!({"type":"user"})],
        );
        let store = Store::new(root.clone());
        assert!(listed(&store).sessions.is_empty());
        let listing = store.list(List {
            seen_since: None,
            transcripts: vec![file.clone()],
            after: None,
        });
        assert_eq!(listing.sessions.len(), 2);
        assert_eq!(listed(&store).sessions.len(), 2, "remembered");
        let since = store.list(List {
            seen_since: Some(u64::MAX),
            transcripts: Vec::new(),
            after: None,
        });
        assert!(since.sessions.is_empty() && since.complete);
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(other).unwrap();
    }

    /// A read goes on from its cursor; a record still being written is left for the next;
    /// a transcript rewritten starts again; a tail reads only the newest whole records, and
    /// a turn begun before it ends without having begun in it.
    #[test]
    fn a_read_goes_on_from_its_cursor() {
        let root = scratch();
        let id = "99999999-9999-4999-8999-999999999999";
        let file = root.join(format!("projects/-w/{id}.jsonl"));
        let asked = json!({"type":"user","uuid":"u1","parentUuid":null,"origin":{"kind":"human"},"message":{"role":"user","content":"first"}});
        let answered = json!({"type":"assistant","uuid":"a1","parentUuid":"u1","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}});
        write(&file, std::slice::from_ref(&asked));
        let mut partial = std::fs::read_to_string(&file).unwrap();
        partial.push_str(r#"{"type":"assistant""#);
        std::fs::write(&file, &partial).unwrap();
        let store = Store::new(root.clone());
        let first = reading(&store, id, None, None);
        assert!(first.whole && !first.reset && !first.more);
        assert!(matches!(
            first.events.as_slice(),
            [
                Event::TurnBegan { .. },
                Event::Words {
                    voice: Voice::Person,
                    ..
                }
            ]
        ));

        write(&file, &[asked.clone(), answered.clone()]);
        let next = reading(&store, id, Some(&first.cursor), None);
        assert!(!next.whole && !next.reset);
        assert!(matches!(
            next.events.as_slice(),
            [
                Event::Words {
                    voice: Voice::Agent,
                    ..
                },
                Event::TurnEnded { .. }
            ]
        ));
        assert!(
            reading(&store, id, Some(&next.cursor), None)
                .events
                .is_empty()
        );

        let tail = reading(
            &store,
            id,
            None,
            Some(answered.to_string().len() as u64 + 1),
        );
        assert!(!tail.whole);
        assert!(matches!(
            tail.events.as_slice(),
            [Event::Words { .. }, Event::TurnEnded { .. }]
        ));

        let replaced = root.join("replaced.jsonl");
        write(&replaced, std::slice::from_ref(&asked));
        std::fs::rename(&replaced, &file).unwrap();
        let again = reading(&store, id, Some(&next.cursor), None);
        assert!(again.reset && again.whole);
        assert!(matches!(
            store.read(Read {
                external_id: id.to_owned(),
                sub_agent: None,
                cursor: Some("1.0.0.0.0".to_owned()),
                tail: None,
            }),
            Err(Error::Invalid(_))
        ));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A rewind leaves both paths in the file, and the conversation is the one it took: a
    /// read finds the path no longer passes the record its cursor followed, and starts
    /// again from the beginning along the new one. What the path left behind spent is
    /// still given, once, by its own response (the runtime's
    /// `claude_code_leaves_the_abandoned_branch_alone`).
    #[test]
    fn a_rewind_reads_again_along_the_path_it_took() {
        let root = scratch();
        let id = "abababab-abab-4bab-8bab-abababababab";
        let file = root.join(format!("projects/-w/{id}.jsonl"));
        let answer = |uuid: &str, response: &str, said: &str, output: u64| {
            json!({"type":"assistant","uuid":uuid,"parentUuid":"a","message":{"id":response,"role":"assistant",
                "model":"claude-opus-5","stop_reason":"end_turn","content":[{"type":"text","text":said}],
                "usage":{"input_tokens":10,"output_tokens":output}}})
        };
        let start = json!({"type":"user","uuid":"a","parentUuid":null,"origin":{"kind":"human"},"message":{"role":"user","content":"start here"}});
        write(
            &file,
            &[start.clone(), answer("b", "m1", "the way nobody took", 5)],
        );
        let store = Store::new(root.clone());
        let first = reading(&store, id, None, None);
        let said = |events: &[Event]| -> Vec<String> {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Words { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        let spent = |events: &[Event]| -> Vec<(String, u64)> {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Tokens {
                        response, output, ..
                    } => Some((response.clone()?, *output)),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(said(&first.events), ["start here", "the way nobody took"]);

        write(
            &file,
            &[
                start,
                answer("b", "m1", "the way nobody took", 5),
                answer("c", "m2", "the way it went", 7),
            ],
        );
        let rewound = reading(&store, id, Some(&first.cursor), None);
        assert!(rewound.reset && rewound.whole);
        assert_eq!(said(&rewound.events), ["start here", "the way it went"]);
        assert_eq!(
            spent(&rewound.events),
            [("m2".to_owned(), 7), ("m1".to_owned(), 5)],
            "the branch left behind spent too"
        );
        let on = reading(&store, id, Some(&rewound.cursor), None);
        assert!(
            !on.reset && on.events.is_empty(),
            "each response given once"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Calls made together are one response written a block a record, each the parent of
    /// the next, and each result is filed under its own call's record (Claude Code 2.1.312):
    /// the path runs through the last call's result alone. Every call still comes back,
    /// once, whichever order the results land in; a result off a branch that does not
    /// split one response is a rewind's, and never ends a call.
    #[test]
    fn every_call_made_together_comes_back() {
        let root = scratch();
        let id = "efefefef-efef-4fef-8fef-efefefefefef";
        let file = root.join(format!("projects/-w/{id}.jsonl"));
        let start = json!({"type":"user","uuid":"u","parentUuid":null,"origin":{"kind":"human"},"message":{"role":"user","content":"look around"}});
        let call = |n: u8, parent: &str| {
            json!({"type":"assistant","uuid":format!("c{n}"),"parentUuid":parent,"message":{"id":"m","role":"assistant",
                "model":"claude-opus-5","content":[{"type":"tool_use","id":format!("t{n}"),"name":"Bash","input":{"command":"ls"}}],
                "usage":{"input_tokens":10,"output_tokens":3}}})
        };
        let result = |call: &str, parent: &str| {
            json!({"type":"user","uuid":format!("r-{call}"),"parentUuid":parent,"message":{"role":"user",
                "content":[{"type":"tool_result","tool_use_id":call,"content":"listed"}]}})
        };
        let made = [
            start.clone(),
            call(1, "u"),
            call(2, "c1"),
            call(3, "c2"),
            result("t3", "c3"),
        ];
        write(&file, &made);
        let store = Store::new(root.clone());
        let back = |events: &[Event]| -> Vec<String> {
            events
                .iter()
                .filter_map(|event| match event {
                    Event::CallEnded { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect()
        };
        let first = reading(&store, id, None, None);
        assert_eq!(back(&first.events), ["t3"]);

        let mut landed = made.to_vec();
        landed.extend([
            result("t1", "c1"),
            result("t2", "c2"),
            result("t9", "u"),
            json!({"type":"assistant","uuid":"d","parentUuid":"r-t3","message":{"id":"n","role":"assistant",
                "model":"claude-opus-5","stop_reason":"end_turn","content":[{"type":"text","text":"done"}],
                "usage":{"input_tokens":10,"output_tokens":1}}}),
        ]);
        write(&file, &landed);
        let next = reading(&store, id, Some(&first.cursor), None);
        assert!(!next.reset);
        assert_eq!(back(&next.events), ["t1", "t2"], "the results off the path");
        assert!(
            reading(&store, id, Some(&next.cursor), None)
                .events
                .is_empty(),
            "each once"
        );
        assert_eq!(
            back(&reading(&store, id, None, None).events),
            ["t3", "t1", "t2"],
            "read whole"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A long, branch-heavy transcript read for the first time is said in batches: what
    /// the branches left behind spent counts against the same bound as the path, so no
    /// read runs past its own, and the cursor goes on from where it stopped among them
    /// until every response off the path is given, each once.
    #[test]
    fn branches_left_behind_are_read_in_batches_and_each_once() {
        let root = scratch();
        let id = "cdcdcdcd-cdcd-4dcd-8dcd-cdcdcdcdcdcd";
        let file = root.join(format!("projects/-w/{id}.jsonl"));
        let start = json!({"type":"user","uuid":"a","parentUuid":null,"origin":{"kind":"human"},"message":{"role":"user","content":"start here"}});
        let mut records = vec![start];
        // Six rewinds, each leaving 1 MiB behind.
        for n in 0..6 {
            records.push(
                json!({"type":"assistant","uuid":format!("gone{n}"),"parentUuid":"a",
                "message":{"id":format!("m{n}"),"role":"assistant","model":"claude-opus-5",
                    "stop_reason":"end_turn","content":[{"type":"text","text":"x".repeat(1 << 20)}],
                    "usage":{"input_tokens":10,"output_tokens":n}}}),
            );
        }
        records.push(json!({"type":"assistant","uuid":"kept","parentUuid":"a",
            "message":{"id":"kept","role":"assistant","model":"claude-opus-5","stop_reason":"end_turn",
                "content":[{"type":"text","text":"the way it went"}],"usage":{"input_tokens":10,"output_tokens":9}}}));
        write(&file, &records);
        let store = Store::new(root.clone());
        let mut cursor: Option<String> = None;
        let mut responses = Vec::new();
        let mut reads = 0;
        loop {
            let read = reading(&store, id, cursor.as_deref(), None);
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
        assert_eq!(responses, ["kept", "m0", "m1", "m2", "m3", "m4", "m5"]);
        #[cfg(unix)]
        {
            let overlay = root.join("overlay-claude");
            std::fs::create_dir_all(&overlay).unwrap();
            std::os::unix::fs::symlink(root.join("projects"), overlay.join("projects")).unwrap();
            let overlay_store = Store::new(overlay);
            assert_eq!(
                overlay_store.find(id).unwrap().0,
                file.canonicalize().unwrap(),
                "symlinked overlay projects root must canonicalize to durable path"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn with_workspaces_lists_session_state_transcripts() {
        let root = scratch();
        let config = scratch();
        let ws = "0199e2a0-1111-7000-8000-000000000001";
        let id = "0199e2a0-2222-7000-8000-000000000002";
        let file = config
            .join("session-state")
            .join(ws)
            .join(".claude/projects/work")
            .join(format!("{id}.jsonl"));
        write(
            &file,
            &[json!({
                "type": "user",
                "uuid": "u1",
                "sessionId": id,
                "cwd": "/tmp/work",
                "timestamp": "2026-12-28T10:00:00Z",
                "message": {"role": "user", "content": "hello workspace"}
            })],
        );
        let store = Store::new(root.clone()).with_workspaces(&config);
        let listed = store.list(List::default());
        assert!(listed.complete);
        assert!(listed.sessions.iter().any(|s| s.external_id == id));
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(config).unwrap();
    }
}
