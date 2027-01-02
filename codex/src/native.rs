//! Who owns a Codex thread natively, and what its turns are.
//!
//! Two owners take words for a thread and stop its turn themselves: the window of the
//! Codex app that owns it, through the app's router ([`crate::router`]); and an app server
//! already running for the thread's home that has it loaded with nothing queued, reached
//! through `codex app-server proxy` (its control socket, which Codex finds itself). A
//! socket that answers is no proof of ownership: the home it says it serves,
//! `thread/loaded/list` and `thread/queue/list` must all agree first.
//!
//! What a thread's turns are is asked of an app server of the driver's own, in the
//! thread's home (`thread/turns/list`), which loads nothing and writes nothing.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steery_driver_common::receipt::{self, DELIVERED, marked};
use steery_sdk::{Error, refusal::Word};
use tokio::sync::OwnedMutexGuard;

use crate::appserver::{AppServer, Failed};

/// How long one look at a thread has.
pub const WITHIN: Duration = Duration::from_secs(8);
const LOADED_PAGES_MAX: usize = 100;
const TURN_PAGES_MAX: usize = 200;
/// Maximum idle lifetime and entry count for warm pooled `codex app-server` readers.
const READER_IDLE_MAX: Duration = Duration::from_secs(300);
const READERS_MAX: usize = 8;

type BinaryStamp = (u64, u64, SystemTime);
type PoolKey = (PathBuf, PathBuf);

struct Pooled {
    server: AppServer,
    stamp: Option<BinaryStamp>,
    used: Instant,
}

type ReaderSlot = Arc<tokio::sync::Mutex<Option<Pooled>>>;

static READERS: LazyLock<Mutex<HashMap<PoolKey, ReaderSlot>>> = LazyLock::new(Mutex::default);

fn binary_stamp(binary: &Path) -> Option<BinaryStamp> {
    let meta = std::fs::metadata(binary).ok()?;
    Some((meta.ino(), meta.len(), meta.modified().ok()?))
}

/// Exclusive lease on a warm pooled `codex app-server` for one `(binary, home)`.
///
/// The server is moved out of the pool slot while leased. Calling [`Reader::close`] after a
/// clean RPC sequence returns a still-healthy process to the pool; dropping early on timeout
/// or error kills the child via `kill_on_drop` so no half-read stream is ever reused.
pub(crate) struct Reader {
    slot: OwnedMutexGuard<Option<Pooled>>,
    stamp: Option<BinaryStamp>,
    server: Option<AppServer>,
}

impl Deref for Reader {
    type Target = AppServer;

    fn deref(&self) -> &Self::Target {
        self.server.as_ref().expect("reader holds an AppServer")
    }
}

impl DerefMut for Reader {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.server.as_mut().expect("reader holds an AppServer")
    }
}

impl Reader {
    /// Return a healthy reader to the warm pool, or close a broken/exited one asynchronously
    /// so cleanup never stalls the caller.
    pub async fn close(mut self) {
        if let Some(mut server) = self.server.take() {
            if server.is_alive() {
                *self.slot = Some(Pooled {
                    server,
                    stamp: self.stamp,
                    used: Instant::now(),
                });
            } else {
                tokio::spawn(async move {
                    server.close().await;
                });
            }
        }
    }
}

/// Either a warm pooled read-only `codex app-server` or an owned `proxy` connection.
pub(crate) enum Server {
    Pooled(Reader),
    Owned(AppServer),
}

impl Deref for Server {
    type Target = AppServer;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Pooled(reader) => reader,
            Self::Owned(server) => server,
        }
    }
}

impl DerefMut for Server {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Pooled(reader) => reader,
            Self::Owned(server) => server,
        }
    }
}

impl Server {
    pub async fn close(self) {
        match self {
            Self::Pooled(reader) => reader.close().await,
            Self::Owned(server) => server.close().await,
        }
    }
}

/// The owner of a thread that runs its turns, as `held` gives it to the runtime and
/// `stop` and `receipt/find` give it back: the window of the app, or a running app
/// server's queue in a home.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Owner {
    App {
        thread: String,
        turn: String,
    },
    Queue {
        home: PathBuf,
        thread: String,
        turn: String,
    },
}

impl Owner {
    pub fn token(&self) -> String {
        serde_json::to_string(self).expect("an owner is JSON")
    }

    pub fn parse(token: &str) -> Option<Self> {
        serde_json::from_str(token).ok()
    }
}

/// One turn as Codex lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub id: String,
    pub status: String,
}

impl Turn {
    pub fn ended(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "interrupted" | "failed")
    }

    pub fn running(&self) -> bool {
        self.status == "inProgress"
    }
}

fn read<T>(result: Result<T, Failed>) -> Result<T, String> {
    result.map_err(|e| e.to_string())
}

/// A warm read-only app server of the driver's own in `home`, its home checked.
/// Reuses an initialized `codex app-server` per `(binary, home)` while the binary metadata
/// stays unchanged, avoiding ~400 ms cold spawns without leaking old processes or blocking
/// caller timeouts on stale-child shutdown.
pub(crate) async fn reader(binary: &Path, home: &Path) -> Result<Reader, String> {
    let key: PoolKey = (binary.to_path_buf(), home.to_path_buf());
    let stamp = binary_stamp(binary);
    let mut retired: Vec<AppServer> = Vec::new();
    let slot = {
        let mut pool = READERS.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() >= READERS_MAX && !pool.contains_key(&key) {
            // First drop unlocked empty or idle-expired slots; never remove a currently leased slot.
            let mut drop_keys = Vec::new();
            for (k, entry) in pool.iter() {
                if let Ok(mut guard) = entry.try_lock() {
                    match guard.as_ref() {
                        None => drop_keys.push(k.clone()),
                        Some(p) if p.used.elapsed() >= READER_IDLE_MAX => {
                            if let Some(old) = guard.take() {
                                retired.push(old.server);
                            }
                            drop_keys.push(k.clone());
                        }
                        Some(_) => {}
                    }
                }
            }
            for k in drop_keys {
                pool.remove(&k);
            }
            // If still at capacity, evict the least-recently-used unlocked idle slot.
            if pool.len() >= READERS_MAX {
                let oldest = pool
                    .iter()
                    .filter_map(|(k, entry)| {
                        let guard = entry.try_lock().ok()?;
                        let used = guard.as_ref()?.used;
                        Some((used, k.clone()))
                    })
                    .min_by_key(|(used, _)| *used)
                    .map(|(_, k)| k);
                if let Some(evict) = oldest
                    && let Some(entry) = pool.remove(&evict)
                    && let Ok(mut guard) = entry.try_lock()
                    && let Some(old) = guard.take()
                {
                    retired.push(old.server);
                }
            }
        }
        Arc::clone(
            pool.entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None))),
        )
    };
    for server in retired {
        tokio::spawn(async move {
            server.close().await;
        });
    }
    let mut guard = slot.lock_owned().await;
    if let Some(mut cached) = guard.take() {
        if cached.stamp == stamp
            && cached.used.elapsed() < READER_IDLE_MAX
            && cached.server.is_alive()
        {
            return Ok(Reader {
                slot: guard,
                stamp,
                server: Some(cached.server),
            });
        }
        tokio::spawn(async move {
            cached.server.close().await;
        });
    }
    let mut command = steery_driver_common::program::helper(binary);
    command.env("CODEX_HOME", home);
    let server = read(AppServer::open(command, false).await)?;
    same_home(&server, home)?;
    Ok(Reader {
        slot: guard,
        stamp,
        server: Some(server),
    })
}

/// The app server already running for `home`, where one owns `thread`: loaded there, its
/// queue readable.
pub async fn queue(binary: &Path, home: &Path, thread: &str) -> Result<AppServer, String> {
    let mut command = steery_driver_common::program::helper(binary);
    command.env("CODEX_HOME", home);
    let mut server = read(AppServer::running(command).await)?;
    same_home(&server, home)?;
    if !loaded(&mut server).await?.contains(thread) {
        return Err("the running Codex app server has not loaded this thread".into());
    }
    queue_empty(&mut server, thread).await?;
    Ok(server)
}

fn same_home(server: &AppServer, home: &Path) -> Result<(), String> {
    let said = server.home().ok_or("Codex did not say its home")?;
    let canonical = |path: &Path| path.canonicalize().ok();
    if said.is_absolute() && canonical(said).is_some() && canonical(said) == canonical(home) {
        Ok(())
    } else {
        Err(format!(
            "this Codex app server serves the home {}",
            said.display()
        ))
    }
}

async fn loaded(server: &mut AppServer) -> Result<HashSet<String>, String> {
    let mut cursor: Option<String> = None;
    let mut cursors = HashSet::new();
    let mut threads = HashSet::new();
    for _ in 0..LOADED_PAGES_MAX {
        let page = read(
            server
                .call(
                    "thread/loaded/list",
                    json!({"cursor": cursor, "limit": 100}),
                )
                .await,
        )?;
        for thread in page
            .get("data")
            .and_then(Value::as_array)
            .ok_or("Codex's loaded page has no data")?
        {
            let thread = thread
                .as_str()
                .ok_or("Codex's loaded thread is not a string")?;
            threads.insert(thread.to_owned());
        }
        match page.get("nextCursor") {
            Some(Value::Null) | None => return Ok(threads),
            Some(Value::String(next)) if !next.is_empty() && cursors.insert(next.clone()) => {
                cursor = Some(next.clone());
            }
            _ => return Err("Codex's loaded pages did not advance".into()),
        }
    }
    Err("Codex's loaded pages exceeded their bound".into())
}

/// Whether nothing waits in the thread's queue.
pub async fn queue_empty(server: &mut AppServer, thread: &str) -> Result<bool, String> {
    let page = read(
        server
            .call("thread/queue/list", json!({"threadId": thread, "limit": 1}))
            .await,
    )?;
    let data = page
        .get("data")
        .and_then(Value::as_array)
        .ok_or("Codex's queue page has no data")?;
    Ok(data.is_empty() && page.get("nextCursor").is_none_or(Value::is_null))
}

/// A queue can disappear between mark and find. The same home still owns its history.
pub(crate) async fn history(
    binary: &Path,
    home: &Path,
    thread: &str,
    queued: bool,
) -> Result<Server, String> {
    if queued && let Ok(owner) = queue(binary, home, thread).await {
        return Ok(Server::Owned(owner));
    }
    reader(binary, home).await.map(Server::Pooled)
}

/// The newest turn of a thread.
pub async fn latest(server: &mut AppServer, thread: &str) -> Result<Option<Turn>, String> {
    let page = read(
        server
            .call(
                "thread/turns/list",
                json!({"threadId": thread, "sortDirection": "desc", "limit": 1, "itemsView": "notLoaded"}),
            )
            .await,
    )?;
    let turns = page
        .get("data")
        .and_then(Value::as_array)
        .ok_or("Codex's turn page has no data")?;
    turns.first().map(turn).transpose()
}

/// A point in a thread's history: its newest turn as it was read, and the person inputs
/// that turn held then. Words told into a turn that runs go into that same turn
/// (`turn/steer`), so what came after the point is a newer turn, or a person input of the
/// point's turn that it did not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Point {
    pub turn: String,
    pub seen: Vec<String>,
}

/// The point of `thread` now, none where it has no turn yet.
pub async fn point(server: &mut AppServer, thread: &str) -> Result<Option<Point>, Error> {
    let page = server
        .call(
            "thread/turns/list",
            json!({"threadId": thread, "sortDirection": "desc", "limit": 1, "itemsView": "full"}),
        )
        .await
        .map_err(|error| {
            // Only a rejection of this exact thread before delivery permits replacement.
            if let Failed::Rpc { code: Some(-32600), message, .. } = &error
                && message
                    .strip_prefix("invalid paginated history lineage for ")
                    .is_some_and(|rest| {
                        rest == thread
                            || rest
                                .strip_prefix(thread)
                                .is_some_and(|tail| tail.starts_with(':'))
                    })
            {
                return Error::refused(Word::Gone, error.to_string());
            }
            steery_driver_common::outcome::failed(error.to_string())
        })?;
    point_of(&page).map_err(steery_driver_common::outcome::unclassified)
}

fn point_of(page: &Value) -> Result<Option<Point>, String> {
    let turns = page
        .get("data")
        .and_then(Value::as_array)
        .ok_or("Codex's turn page has no data")?;
    let Some(newest) = turns.first() else {
        return Ok(None);
    };
    let seen = inputs(newest)?
        .map(|item| {
            item.get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "a Codex person input has no id".to_owned())
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(Point {
        turn: turn(newest)?.id,
        seen,
    }))
}

fn turn(turn: &Value) -> Result<Turn, String> {
    Ok(Turn {
        id: turn
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or("a Codex turn has no id")?
            .to_owned(),
        status: turn
            .get("status")
            .and_then(Value::as_str)
            .ok_or("a Codex turn has no status")?
            .to_owned(),
    })
}

/// The turns of a thread, newest first, page by page, until `stop` says enough.
async fn pages(
    server: &mut AppServer,
    thread: &str,
    items: &str,
    mut each: impl FnMut(&Value) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut cursor: Option<String> = None;
    let mut cursors = HashSet::new();
    let mut seen = HashSet::new();
    for _ in 0..TURN_PAGES_MAX {
        let page = read(
            server
                .call(
                    "thread/turns/list",
                    json!({"threadId": thread, "sortDirection": "desc", "limit": 50,
                           "itemsView": items, "cursor": cursor}),
                )
                .await,
        )?;
        for value in page
            .get("data")
            .and_then(Value::as_array)
            .ok_or("Codex's turn page has no data")?
        {
            let found = turn(value)?;
            if !seen.insert(found.id) {
                return Err("Codex listed a turn twice".into());
            }
            if each(value)? {
                return Ok(true);
            }
        }
        match page.get("nextCursor") {
            Some(Value::String(next)) if !next.is_empty() && cursors.insert(next.clone()) => {
                cursor = Some(next.clone());
            }
            Some(Value::Null) | None => return Ok(false),
            _ => return Err("Codex's turn pages did not advance".into()),
        }
    }
    Err("Codex's turn pages exceeded their bound".into())
}

/// One turn of a thread by its id.
pub async fn find(
    server: &mut AppServer,
    thread: &str,
    expected: &str,
) -> Result<Option<Turn>, String> {
    let mut found = None;
    pages(server, thread, "notLoaded", |value| {
        let listed = turn(value)?;
        if listed.id == expected {
            found = Some(listed);
            return Ok(true);
        }
        Ok(false)
    })
    .await?;
    Ok(found)
}

/// Count new inputs, including steers within the turn that was already open.
pub async fn carrying(
    server: &mut AppServer,
    thread: &str,
    before: Option<&Point>,
    marker: &str,
) -> Result<Option<String>, String> {
    let mut found = None;
    let reached = pages(server, thread, "full", |value| {
        let id = turn(value)?.id;
        let point = before.filter(|point| point.turn == id);
        let held = point.map_or(&[][..], |point| point.seen.as_slice());
        let count = matching_inputs(value, held, |text| marked(text, marker))?;
        if count > 0 {
            receipt::once(count + usize::from(found.is_some()))?;
            found = Some(id);
        }
        Ok(point.is_some())
    })
    .await?;
    if before.is_some() && !reached {
        return Err("the turn marked before is gone from Codex's history".into());
    }
    Ok(found)
}

/// How many of a thread's newest turns are looked through for a say's words.
const TAKEN_WITHIN: usize = 50;

/// The words a say put in, as a turn's person input is matched to them: the delivery
/// marker they carry whole, else the words themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Words {
    Marker(String),
    Text(String),
}

impl Words {
    /// The words of the say `id`: its delivery's marker where they carry it.
    pub fn of(words: &str, id: &str) -> Self {
        let marker = format!("{DELIVERED}{id}");
        match marked(words, &marker) {
            true => Self::Marker(marker),
            false => Self::Text(words.trim().to_owned()),
        }
    }

    fn in_text(&self, text: &str) -> bool {
        match self {
            Self::Marker(marker) => marked(text, marker),
            Self::Text(words) => text.trim() == words,
        }
    }
}

/// A turn that took a say's words, and the error it failed on, as Codex lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taking {
    pub turn: Turn,
    pub error: Option<String>,
}

/// For each of `asked`, the newest turn past its own [`Point`] whose person input carries
/// its words, among the thread's [`TAKEN_WITHIN`] newest turns: the point's turn itself
/// only by a person input it did not hold at the point.
pub async fn taking(
    server: &mut AppServer,
    thread: &str,
    asked: &[(Option<&Point>, &Words)],
) -> Result<Vec<Option<Taking>>, String> {
    let mut found: Vec<Option<Taking>> = vec![None; asked.len()];
    let mut passed = vec![false; asked.len()];
    let mut seen = 0;
    pages(server, thread, "full", |value| {
        let listed = turn(value)?;
        seen += 1;
        for (at, (before, words)) in asked.iter().enumerate() {
            if found[at].is_some() || passed[at] {
                continue;
            }
            let held: &[String] = match before {
                Some(point) if point.turn == listed.id => {
                    passed[at] = true;
                    &point.seen
                }
                _ => &[],
            };
            if carries(value, held, |text| words.in_text(text))? {
                found[at] = Some(Taking {
                    turn: listed.clone(),
                    error: value
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
        }
        Ok(seen >= TAKEN_WITHIN
            || found
                .iter()
                .zip(&passed)
                .all(|(found, passed)| found.is_some() || *passed))
    })
    .await?;
    Ok(found)
}

/// Whether a person input of `turn`, other than those `held` names, has a text `holds`
/// takes.
fn carries(turn: &Value, held: &[String], holds: impl Fn(&str) -> bool) -> Result<bool, String> {
    Ok(matching_inputs(turn, held, holds)? > 0)
}

fn matching_inputs(
    turn: &Value,
    held: &[String],
    holds: impl Fn(&str) -> bool,
) -> Result<usize, String> {
    let mut matches = 0;
    for item in inputs(turn)? {
        if !held.is_empty() {
            let id = item.get("id").and_then(Value::as_str).ok_or("a Codex person input has no id")?;
            if held.iter().any(|seen| seen == id) {
                continue;
            }
        }
        let content = item
            .get("content")
            .and_then(Value::as_array)
            .ok_or("a Codex person input has no content")?;
        if content.iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .any(&holds)
        {
            matches += 1;
        }
    }
    Ok(matches)
}

/// The person inputs of a turn whose items Codex loaded.
fn inputs(turn: &Value) -> Result<impl Iterator<Item = &Value>, String> {
    if turn.get("itemsView").and_then(Value::as_str) != Some("full") {
        return Err("Codex did not load the turn's items".into());
    }
    let items = turn
        .get("items")
        .and_then(Value::as_array)
        .ok_or("a Codex turn has no items")?;
    Ok(items
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("userMessage")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_owner_token_says_itself_back() {
        let owner = Owner::Queue {
            home: "/h/.codex".into(),
            thread: "t".into(),
            turn: "u".into(),
        };
        assert_eq!(Owner::parse(&owner.token()), Some(owner));
        assert_eq!(Owner::parse("{\"app\":{\"thread\":\"t\"}}"), None);
    }

    /// A turn carries a say's words where its person input holds the delivery marker
    /// whole, or, for words of no delivery, is those words.
    #[test]
    fn a_turn_s_items_say_whether_it_carries_the_words() {
        let full = json!({"id": "t1", "status": "completed", "itemsView": "full", "items": [
            {"type": "userMessage", "content": [{"type": "text", "text": "do it steery-delivery:d1"}]}]});
        let holds = |words: Words| carries(&full, &[], |text| words.in_text(text));
        assert_eq!(
            Words::of("do it steery-delivery:d1", "d1"),
            Words::Marker("steery-delivery:d1".into())
        );
        assert_eq!(holds(Words::of("do it steery-delivery:d1", "d1")), Ok(true));
        assert_eq!(
            holds(Words::of("do it steery-delivery:d10", "d1")),
            Ok(false)
        );
        assert_eq!(
            holds(Words::of(" do it steery-delivery:d1\n", "r1")),
            Ok(true)
        );
        assert_eq!(holds(Words::of("do it", "r1")), Ok(false));
        assert!(
            carries(&json!({"id": "t1", "itemsView": "notLoaded"}), &[], |_| {
                true
            })
            .is_err()
        );
    }

    /// An app server that serves `CODEX_HOME` and lists a thread's turns as `pages` says,
    /// by cursor (`start` the first).
    fn app_server(dir: &Path, pages: &Value) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("pages.json"), serde_json::to_vec(pages).unwrap()).unwrap();
        let binary = dir.join("codex");
        std::fs::write(
            &binary,
            r#"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    request = json.loads(line)
    if 'id' not in request:
        continue
    method = request.get('method')
    if method == 'initialize':
        result = {'codexHome': os.environ['CODEX_HOME']}
    elif method == 'thread/turns/list':
        with open(os.path.join(os.path.dirname(__file__), 'pages.json')) as f:
            pages = json.load(f)
        if 'error' in pages:
            print(json.dumps({'id': request['id'], 'error': pages['error']}), flush=True)
            continue
        result = pages[request['params'].get('cursor') or 'start']
    else:
        result = {}
    print(json.dumps({'id': request['id'], 'result': result}), flush=True)
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        binary
    }

    fn listed(id: &str, marked: bool) -> Value {
        let items = match marked {
            true => {
                json!([{"type": "userMessage", "id": "new", "content": [{"type": "text", "text": "steery-delivery:d1"}]}])
            }
            false => json!([{"type": "agentMessage", "text": "steery-delivery:d1"}]),
        };
        json!({"id": id, "status": "completed", "itemsView": "full", "items": items})
    }

    /// The words went in as exactly one turn from the one marked before on, read page by
    /// page: the marked turn itself where they were steered into it as it ran. None is no
    /// receipt yet; two, the mark gone, a turn listed twice, or pages that do not advance
    /// are refused.
    #[tokio::test]
    async fn only_one_turn_after_the_mark_carries_the_words() {
        let dir =
            std::env::temp_dir().join(format!("steery-codex-carrying-{}", uuid::Uuid::now_v7()));
        let mut old = listed("t1", true);
        old["items"][0]["id"] = json!("old");
        let mut twice = listed("t1", true);
        let mut second = twice["items"][0].clone();
        second["id"] = json!("another");
        twice["items"].as_array_mut().unwrap().push(second);
        let before = listed("t1", false);
        let page = |data: Vec<Value>, next: Value| json!({"data": data, "nextCursor": next});
        let binary = app_server(&dir, &json!({"start": page(vec![old.clone()], Value::Null)}));
        let mut server = reader(&binary, &dir).await.unwrap();
        let boundary = point(&mut server, "thread").await.unwrap();
        server.close().await;
        let scenarios = [
            (json!({"start": page(vec![old], Value::Null)}), Ok(None)),
            (json!({"start": page(vec![twice], Value::Null)}), Err(())),
            (
                json!({"start": page(vec![listed("t2", false), before.clone()], Value::Null)}),
                Ok(None),
            ),
            (
                json!({"start": page(vec![listed("t3", true)], json!("p2")),
                       "p2": page(vec![listed("t2", false), before.clone()], Value::Null)}),
                Ok(Some("t3".to_owned())),
            ),
            (
                json!({"start": page(vec![listed("t1", true)], Value::Null)}),
                Ok(Some("t1".to_owned())),
            ),
            (
                json!({"start": page(vec![listed("t3", true), listed("t2", true), before.clone()], Value::Null)}),
                Err(()),
            ),
            (
                json!({"start": page(vec![listed("t2", true)], Value::Null)}),
                Err(()),
            ),
            (
                json!({"start": page(vec![listed("t2", true)], json!(5))}),
                Err(()),
            ),
            (
                json!({"start": page(vec![listed("t2", true)], json!("loop")),
                       "loop": page(Vec::new(), json!("loop"))}),
                Err(()),
            ),
            (
                json!({"start": page(vec![listed("t2", true), listed("t2", true), before.clone()], Value::Null)}),
                Err(()),
            ),
        ];
        for (pages, expected) in scenarios {
            let binary = app_server(&dir, &pages);
            let mut server = reader(&binary, &dir).await.unwrap();
            let found = carrying(&mut server, "thread", boundary.as_ref(), "steery-delivery:d1").await;
            server.close().await;
            assert_eq!(found.map_err(|_| ()), expected, "{pages}");
        }
        for message in [
            "invalid paginated history lineage for thread",
            "invalid paginated history lineage for thread: paginated rollout path does not have a canonical rollout filename",
        ] {
            let error = json!({"error": {
                "code": -32600, "message": message
            }});
            let binary = app_server(&dir, &error);
            let mut server = reader(&binary, &dir).await.unwrap();
            assert!(
                matches!(
                    point(&mut server, "thread").await,
                    Err(Error::Refused(outcome)) if outcome.word == Word::Gone
                ),
                "expected Gone for {message}"
            );
            assert!(
                !matches!(
                    point(&mut server, "other").await,
                    Err(Error::Refused(outcome)) if outcome.word == Word::Gone
                ),
                "must not match other thread for {message}"
            );
            assert!(
                !matches!(
                    point(&mut server, "thre").await,
                    Err(Error::Refused(outcome)) if outcome.word == Word::Gone
                ),
                "must not prefix-match partial thread id for {message}"
            );
            assert!(
                carrying(&mut server, "thread", boundary.as_ref(), "steery-delivery:d1")
                    .await
                    .is_err()
            );
            server.close().await;
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Each say's words are found in the newest turn past its point that carries them, with
    /// the error it failed on: the point's turn only by an input it did not hold then, as
    /// words steered into it. Words whose point is reached first, or that no turn carries,
    /// have none.
    #[tokio::test]
    async fn each_say_s_words_are_found_in_the_turn_that_took_them() {
        let dir =
            std::env::temp_dir().join(format!("steery-codex-taking-{}", uuid::Uuid::now_v7()));
        let said = |id: &str, status: &str, texts: &[&str]| {
            let items: Vec<Value> = texts
                .iter()
                .enumerate()
                .map(|(at, text)| {
                    json!({"type": "userMessage", "id": format!("{id}-{at}"),
                    "content": [{"type": "text", "text": text}]})
                })
                .collect();
            json!({"id": id, "status": status, "itemsView": "full", "error": null, "items": items})
        };
        let mut failed = said("t2", "failed", &["go on"]);
        failed["error"] = json!({"message": "usage limit"});
        let pages = json!({"start": {"data": [said("t3", "inProgress", &["a steery-delivery:d1", "more"]),
            failed, said("t1", "completed", &["go on"])], "nextCursor": null}});
        let binary = app_server(&dir, &pages);
        let mut server = reader(&binary, &dir).await.unwrap();
        let (marker, text, other, steered) = (
            Words::of("a steery-delivery:d1", "d1"),
            Words::of("go on", "r1"),
            Words::of("b steery-delivery:d9", "d9"),
            Words::of("more", "r2"),
        );
        let point = |turn: &str, seen: &[&str]| Point {
            turn: turn.to_owned(),
            seen: seen.iter().map(|id| (*id).to_owned()).collect(),
        };
        let (at_t1, at_t2, at_t3, t3_ran) = (
            point("t1", &["t1-0"]),
            point("t2", &["t2-0"]),
            point("t3", &["t3-0", "t3-1"]),
            point("t3", &["t3-0"]),
        );
        let found = taking(
            &mut server,
            "thread",
            &[
                (Some(&at_t2), &marker),
                (Some(&at_t1), &text),
                (Some(&at_t3), &text),
                (None, &other),
                (Some(&t3_ran), &steered),
                (Some(&at_t3), &steered),
            ],
        )
        .await
        .unwrap();
        server.close().await;
        let turn = |found: &Option<Taking>| {
            found
                .as_ref()
                .map(|found| (found.turn.id.clone(), found.error.clone()))
        };
        assert_eq!(turn(&found[0]), Some(("t3".to_owned(), None)));
        assert_eq!(
            turn(&found[1]),
            Some(("t2".to_owned(), Some("usage limit".to_owned())))
        );
        assert_eq!(turn(&found[2]), None);
        assert_eq!(turn(&found[3]), None);
        assert_eq!(turn(&found[4]), Some(("t3".to_owned(), None)));
        assert_eq!(turn(&found[5]), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An app server is the driver's only where it serves the home asked for.
    #[tokio::test]
    async fn an_app_server_of_another_home_is_refused() {
        let dir = std::env::temp_dir().join(format!("steery-codex-home-{}", uuid::Uuid::now_v7()));
        let binary = app_server(&dir, &json!({}));
        let mut command = steery_driver_common::program::helper(&binary);
        command.env("CODEX_HOME", dir.join("elsewhere"));
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        let server = AppServer::open(command, false).await.unwrap();
        assert!(same_home(&server, &dir).is_err());
        assert!(same_home(&server, &dir.join("elsewhere")).is_ok());
        server.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Repeated `reader` calls for the same `(binary, home)` reuse one warm initialized
    /// `codex app-server` subprocess instead of cold-spawning on every read.
    #[tokio::test]
    async fn reader_reuses_warm_app_server_across_calls() {
        let dir = std::env::temp_dir().join(format!("steery-codex-pool-{}", uuid::Uuid::now_v7()));
        let spawns = dir.join("spawns.log");
        let binary = app_server(&dir, &json!({"start": {"data": [], "nextCursor": null}}));
        // Wrap the mock script so each fresh subprocess launch appends one line to `spawns.log`.
        let wrapper = dir.join("codex-counted");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho x >> {}\nexec {} \"$@\"\n",
                spawns.display(),
                binary.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut first = reader(&wrapper, &dir).await.unwrap();
        assert_eq!(latest(&mut first, "thread").await.unwrap(), None);
        first.close().await;

        let mut second = reader(&wrapper, &dir).await.unwrap();
        assert_eq!(latest(&mut second, "thread").await.unwrap(), None);
        second.close().await;

        let lines = std::fs::read_to_string(&spawns).unwrap();
        assert_eq!(lines.lines().count(), 1, "expected 1 warm spawn, got {lines:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
