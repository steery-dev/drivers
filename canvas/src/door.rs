//! Steery's plugin door, version 1 (PROTOCOL.md §4.4; API.md §8.4), as a turn speaks it: one
//! WebSocket per turn process to the runtime at `<CANVAS_HOME>/steery.json`'s `door`. It
//! carries the transcript's records (`entries`), each drawer's lines as they stream (`live`),
//! the turn's state, and its end (`settle`).
//!
//! The turn hands the door notes in its own order ([`Door::append`], [`Door::live`],
//! [`Door::state`]); one thread dials, sends them in that order, answers the runtime's asks,
//! and redials after a drop. Words said while the turn draws, `steer` or `queue`, are held
//! (`{queued_at}`), and the turn draws them next, one say at a time ([`Door::next`]): a
//! drawing in hand ends first, unless a `force` cuts it. `stop` ends the turn as
//! `interrupted`. Picks and compactions are refused.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;
use steery_driver_common::door::{
    ANSWERS_KEPT, DIAL_WITHIN as WELCOMED_WITHIN, REDIAL_FIRST as REDIAL_MIN,
    REDIAL_MOST as REDIAL_MAX, REDIAL_OLD as VERSION_WAIT, answer_frame, ask_id, queued_value,
    stopped_value, taken_value,
};
use steery_sdk::wire::door::refusal::{ENDING, NOT_TAKEN};
use steery_sdk::wire::door::{
    Ask, DOOR, DoorMode, LIVE_EVERY_MS, Live, LiveEnd, LivePart, LiveStop, PluginFrame,
    RECORDS_MAX, RuntimeFrame, close,
};
use steery_sdk::wire::harness::{LiveState, Record, TurnState, Voice};
use tokio::sync::Notify;
use tungstenite::protocol::frame::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

/// The harness a hello names.
const HARNESS: &str = "canvas";
const LIVE_EVERY: Duration = Duration::from_millis(LIVE_EVERY_MS);
/// How long a read waits before the thread looks at what it has to send while drawing.
const POLL: Duration = Duration::from_millis(2);
/// Longer poll interval while idle with no pending notes or live texts.
const POLL_IDLE: Duration = Duration::from_millis(10);
/// How long a settle waits for its answer, and the close for the runtime's.
const SETTLE_WAIT: Duration = Duration::from_secs(1);
const CLOSED_WITHIN: Duration = Duration::from_millis(500);

/// The door that `steery.json` in `root` names, where it names one, with any `/t/<token>`
/// segment stripped so authentication always uses the `0600` `door-token` bearer header.
pub fn url(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("steery.json")).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    json["door"]
        .as_str()
        .filter(|door| !door.is_empty())
        .map(steery_driver_common::door::strip_url_token)
}

/// What the turn hands the door, in its order.
enum Note {
    /// The record at this index was appended.
    Record(usize),
    /// A drawer's lines and any thinking text so far, and its end with the last of them.
    Live {
        message: String,
        at: u64,
        text: String,
        thought: String,
        end: Option<LiveStop>,
    },
    /// The state changed.
    State,
}

struct Inner {
    /// Every record of the transcript, in order.
    records: Vec<Value>,
    notes: VecDeque<Note>,
    state: LiveState,
    /// Every say of the turn, in the order the runtime said them.
    said: Vec<Said>,
    /// The turn takes no more words: a say from here on is answered `ending`.
    closing: bool,
    /// The turn ended so: settle and close.
    settle: Option<TurnState>,
}

impl Inner {
    /// The ids of the says the turn took.
    fn says(&self) -> Vec<String> {
        self.said
            .iter()
            .filter(|said| said.taken_at.is_some())
            .map(|said| said.id.clone())
            .collect()
    }

    /// The state, with the says the turn took and whether words wait, sent next.
    fn restate(&mut self) {
        let says = self.says();
        if let Some(turn) = self.state.turn.as_mut() {
            turn.says = says;
        }
        self.state.pending = self.said.iter().any(Said::held).then_some(true);
        self.notes.push_back(Note::State);
    }
}

/// Words the runtime said into the turn.
struct Said {
    id: String,
    throw: Option<String>,
    words: String,
    queued_at: u64,
    taken_at: Option<u64>,
    /// A `force` asked for them: the drawing in hand stops.
    forced: bool,
    /// The turn ended without them.
    let_go: bool,
}

impl Said {
    fn held(&self) -> bool {
        self.taken_at.is_none() && !self.let_go
    }

    /// The answer under `ask` to a say of these words: `None` while they are held.
    fn answer(&self, ask: &str) -> Option<String> {
        if let Some(taken_at) = self.taken_at {
            return Some(ok(ask, taken_value(self.queued_at, taken_at)));
        }
        self.let_go.then(|| {
            refused(
                ask,
                NOT_TAKEN,
                "the canvas turn ended before it took the words",
            )
        })
    }
}

struct Shared {
    inner: Mutex<Inner>,
    url: String,
    steery_config: Option<PathBuf>,
    session: String,
    cwd: PathBuf,
    /// The runtime's `stop`.
    stop: Arc<Notify>,
    /// A `force` of held words.
    forced: Notify,
}

fn locked(shared: &Shared) -> MutexGuard<'_, Inner> {
    shared.inner.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A connected, or redialling, door.
pub struct Door {
    shared: Arc<Shared>,
    io: Option<JoinHandle<()>>,
}

impl Door {
    /// Dials the door at `url` for the session `session`, whose transcript holds `records`;
    /// the runtime's `stop` notifies `stop`.
    pub fn open(
        url: String,
        steery_config: Option<PathBuf>,
        session: String,
        cwd: PathBuf,
        records: Vec<Value>,
        state: LiveState,
        stop: Arc<Notify>,
    ) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                records,
                notes: VecDeque::new(),
                state,
                said: Vec::new(),
                closing: false,
                settle: None,
            }),
            url,
            steery_config,
            session,
            cwd,
            stop,
            forced: Notify::new(),
        });
        let io = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || run(&shared)
        });
        Self {
            shared,
            io: Some(io),
        }
    }

    /// A record the turn appended to the transcript.
    pub fn append(&self, record: Value) {
        let mut inner = locked(&self.shared);
        inner.records.push(record);
        let at = inner.records.len() - 1;
        inner.notes.push_back(Note::Record(at));
    }

    /// The lines and any thinking text of the model call `message` so far; `end` with the last.
    pub fn live(&self, message: &str, text: &str, thought: &str, end: Option<LiveStop>) {
        locked(&self.shared).notes.push_back(Note::Live {
            message: message.to_owned(),
            at: crate::transcript::now(),
            text: text.to_owned(),
            thought: thought.to_owned(),
            end,
        });
    }

    pub fn state(&self, state: LiveState) {
        let mut inner = locked(&self.shared);
        inner.state = state;
        inner.restate();
    }

    /// The first words held for the turn, taken into it now. `None` where none wait: the
    /// turn then takes no more, and a say from here on is answered `ending`.
    pub fn next(&self) -> Option<String> {
        let mut inner = locked(&self.shared);
        let Some(said) = inner.said.iter_mut().find(|said| said.held()) else {
            inner.closing = true;
            return None;
        };
        said.taken_at = Some(crate::transcript::now());
        let words = said.words.clone();
        inner.restate();
        Some(words)
    }

    /// Resolves once a `force` asks for held words: the drawing in hand stops for them.
    pub async fn forced(&self) {
        loop {
            let forced = self.shared.forced.notified();
            if locked(&self.shared)
                .said
                .iter()
                .any(|said| said.forced && said.held())
            {
                return;
            }
            forced.await;
        }
    }

    /// The turn ends: it takes no more words, and held words are let go, so a say of them
    /// asked again is answered `not-taken`. The ids of the says it took.
    pub fn let_go(&self) -> Vec<String> {
        let mut inner = locked(&self.shared);
        inner.closing = true;
        for said in inner.said.iter_mut().filter(|said| said.held()) {
            said.let_go = true;
        }
        inner.says()
    }

    /// The turn's end, after its last record: `settle`, up to 1 s for its answer, then the
    /// close with 1000.
    pub fn settle(mut self, outcome: TurnState) {
        locked(&self.shared).settle = Some(outcome);
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}

/// One voice of a message on the door: what of it went out on this connection.
#[derive(Default)]
struct VoicedText {
    text: String,
    /// Unicode scalars sent.
    sent: usize,
    /// UTF-8 byte offset matching `sent` so flushes stay O(delta) instead of O(N).
    sent_bytes: usize,
}

impl VoicedText {
    fn reset(&mut self) {
        self.sent = 0;
        self.sent_bytes = 0;
    }

    fn take_part(&mut self, voice: Voice) -> Option<LivePart> {
        if self.sent_bytes > self.text.len() || !self.text.is_char_boundary(self.sent_bytes) {
            self.reset();
        }
        if self.sent_bytes == self.text.len() {
            return None;
        }
        let new = self.text[self.sent_bytes..].to_owned();
        let from = u32::try_from(self.sent).unwrap_or(u32::MAX);
        self.sent += new.chars().count();
        self.sent_bytes = self.text.len();
        Some(LivePart {
            voice,
            from,
            text: new,
        })
    }
}

/// One message's lines and thinking text on the door: what went out on this connection.
struct Text {
    message: String,
    first_at: u64,
    at: u64,
    agent: VoicedText,
    thought: VoicedText,
    end: Option<LiveStop>,
    dirty: bool,
}

/// What the thread keeps across connections.
struct Io {
    texts: Vec<Text>,
    answers: HashMap<String, String>,
    order: VecDeque<String>,
    /// Says asked again while their words are held, by the ask's id and the say's: each is
    /// answered once the turn takes the words or lets them go.
    owed: Vec<(String, String)>,
    /// The runtime spoke another door version: nothing more goes out.
    mute: bool,
}

impl Io {
    /// A note, where no connection carries it: the records and the state go again after
    /// the next welcome.
    fn keep(&mut self, note: Note) {
        if let Note::Live {
            message,
            at,
            text,
            thought,
            end,
        } = note
        {
            match self.texts.iter_mut().find(|t| t.message == message) {
                Some(held) => {
                    held.at = at;
                    held.agent.text = text;
                    held.thought.text = thought;
                    held.end = end;
                    held.dirty = true;
                }
                None => self.texts.push(Text {
                    message,
                    first_at: at,
                    at,
                    agent: VoicedText {
                        text,
                        sent: 0,
                        sent_bytes: 0,
                    },
                    thought: VoicedText {
                        text: thought,
                        sent: 0,
                        sent_bytes: 0,
                    },
                    end,
                    dirty: true,
                }),
            }
        }
    }
}

enum Served {
    /// The turn settled.
    Ended,
    /// The runtime closed it with this code.
    Closed(u16),
    Dropped,
}

/// Dials, serves and redials until the turn settles, or the runtime says not to dial again.
fn run(shared: &Shared) {
    let mut io = Io {
        texts: Vec::new(),
        answers: HashMap::new(),
        order: VecDeque::new(),
        owed: Vec::new(),
        mute: false,
    };
    let mut wait = REDIAL_MIN;
    loop {
        match dial(shared, &mut io) {
            Ok(mut conn) => {
                wait = REDIAL_MIN;
                match conn.serve(shared, &mut io) {
                    Served::Ended => return,
                    // No dial again: the turn's notes from here on reach no one.
                    Served::Closed(close::HELLO | close::REPLACED | 1000) => return,
                    Served::Closed(close::VERSION) => wait = VERSION_WAIT,
                    Served::Closed(_) | Served::Dropped => {}
                }
            }
            Err(why) => eprintln!("steery door: {why}"),
        }
        if io.mute || idle(shared, &mut io, Instant::now() + wait) {
            return;
        }
        wait = (wait * 2).min(REDIAL_MAX);
    }
}

/// Keeps the turn's notes with no connection until `until`: whether the turn settled
/// meanwhile.
fn idle(shared: &Shared, io: &mut Io, until: Instant) -> bool {
    loop {
        let (notes, settled) = {
            let mut inner = locked(shared);
            (std::mem::take(&mut inner.notes), inner.settle.is_some())
        };
        for note in notes {
            io.keep(note);
        }
        if settled {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(POLL);
    }
}

/// A welcomed connection.
struct Conn {
    socket: WebSocket<TcpStream>,
    /// The runtime takes records: the index past the last one sent.
    entries: Option<usize>,
    live: bool,
    lived_at: Instant,
}

fn frame(frame: &PluginFrame) -> String {
    serde_json::to_string(frame).expect("a door frame writes")
}

/// The hello said and the welcome read, and what the welcome asks sent: the records after
/// its `after`, the state, every message's lines from their start.
fn dial(shared: &Shared, io: &mut Io) -> Result<Conn, String> {
    let host = shared
        .url
        .strip_prefix("ws://")
        .and_then(|rest| rest.split('/').next())
        .ok_or_else(|| format!("door {} is no ws:// URL", shared.url))?;
    let address = host
        .to_socket_addrs()
        .map_err(|e| format!("door {host}: {e}"))?
        .next()
        .ok_or_else(|| format!("door {host} names no address"))?;
    let stream = TcpStream::connect_timeout(&address, WELCOMED_WITHIN)
        .map_err(|e| format!("door {host}: {e}"))?;
    stream
        .set_read_timeout(Some(WELCOMED_WITHIN))
        .map_err(|e| e.to_string())?;
    let _ = stream.set_nodelay(true);
    let mut request =
        tungstenite::client::IntoClientRequest::into_client_request(shared.url.as_str())
            .map_err(|e| format!("door request: {e}"))?;
    if let Some(bearer) = steery_driver_common::door::bearer_header_for_url(
        &shared.url,
        shared.steery_config.as_deref(),
    ) && let Ok(value) = tungstenite::http::HeaderValue::from_str(&bearer)
    {
        request
            .headers_mut()
            .insert(tungstenite::http::header::AUTHORIZATION, value);
    }
    let (mut socket, _) = tungstenite::client(request, stream)
        .map_err(|e| format!("door handshake: {e}"))?;
    let hello = PluginFrame::Hello {
        door: DOOR,
        harness: HARNESS.into(),
        pid: std::process::id(),
        session_id: shared.session.clone(),
        mode: DoorMode::Print,
        lead: None,
        state: Some(locked(shared).state.clone()),
        cwd: Some(shared.cwd.clone()),
    };
    socket
        .send(Message::text(frame(&hello)))
        .map_err(|e| format!("door hello: {e}"))?;
    let welcome = loop {
        match socket.read().map_err(|e| format!("door welcome: {e}"))? {
            Message::Text(text) => break text,
            Message::Close(closed) => {
                return Err(format!(
                    "door closed before its welcome: {}",
                    closed.map_or(1005, |c| u16::from(c.code))
                ));
            }
            _ => {}
        }
    };
    let (entries, live) = match serde_json::from_str::<RuntimeFrame>(welcome.as_str()) {
        Ok(RuntimeFrame::Welcome {
            door: DOOR,
            entries,
            live,
            ..
        }) => (entries, live),
        Ok(RuntimeFrame::Welcome { door, .. }) => {
            io.mute = true;
            return Err(format!("the runtime speaks door {door}, not {DOOR}"));
        }
        _ => return Err(format!("door welcome unread: {}", welcome.as_str())),
    };
    socket
        .get_ref()
        .set_read_timeout(Some(POLL))
        .map_err(|e| e.to_string())?;
    let mut conn = Conn {
        socket,
        entries: None,
        live,
        lived_at: Instant::now() - LIVE_EVERY,
    };
    let (notes, from, state) = {
        let mut inner = locked(shared);
        let from = entries.map(|entries| match entries.after {
            None => Ok(0),
            Some(after) => inner
                .records
                .iter()
                .position(|record| record["id"].as_str() == Some(after.as_str()))
                .map(|at| at + 1)
                .ok_or(after),
        });
        (std::mem::take(&mut inner.notes), from, inner.state.clone())
    };
    // What came before the welcome goes out whole below.
    for note in notes {
        io.keep(note);
    }
    match from {
        Some(Ok(from)) => {
            conn.entries = Some(from);
            conn.records(shared, None)?;
        }
        Some(Err(after)) => conn.send(&PluginFrame::Lost {
            why: format!("this transcript holds no record {after}"),
        })?,
        None => {}
    }
    conn.send(&PluginFrame::State { state })?;
    for text in &mut io.texts {
        text.agent.reset();
        text.thought.reset();
        text.dirty = true;
    }
    conn.lives(io, false)?;
    Ok(conn)
}

impl Conn {
    fn send(&mut self, said: &PluginFrame) -> Result<(), String> {
        self.socket
            .send(Message::text(frame(said)))
            .map_err(|e| format!("door: {e}"))
    }

    /// The records not sent yet, as `entries` frames of at most [`RECORDS_MAX`] bytes; a
    /// larger record goes as its id alone.
    fn records(&mut self, shared: &Shared, through: Option<usize>) -> Result<(), String> {
        let Some(mut at) = self.entries else {
            return Ok(());
        };
        let frames = {
            let inner = locked(shared);
            let end = through.map_or(inner.records.len(), |through| through + 1);
            let records = &inner.records[..end];
            let mut frames = Vec::new();
            while at < records.len() {
                let after = at
                    .checked_sub(1)
                    .and_then(|before| records[before]["id"].as_str().map(str::to_owned));
                let (mut batch, mut bytes) = (Vec::new(), 0);
                while at < records.len() {
                    let record = &records[at];
                    let size = record.to_string().len();
                    if !batch.is_empty() && bytes + size > RECORDS_MAX {
                        break;
                    }
                    bytes += size;
                    batch.push(Record {
                        id: record["id"].as_str().unwrap_or_default().to_owned(),
                        value: (size <= RECORDS_MAX).then(|| record.clone()),
                    });
                    at += 1;
                }
                frames.push(frame(&PluginFrame::Entries {
                    after,
                    records: batch,
                }));
            }
            frames
        };
        self.entries = Some(at);
        for said in frames {
            self.socket
                .send(Message::text(said))
                .map_err(|e| format!("door: {e}"))?;
        }
        Ok(())
    }

    /// Each message's lines that changed, from where its last frame ended. `now` sends them
    /// immediately (for ordering ahead of a record, state, or settle) without sleeping on the
    /// door thread.
    fn lives(&mut self, io: &mut Io, now: bool) -> Result<(), String> {
        if !self.live || !io.texts.iter().any(|t| t.dirty) {
            return Ok(());
        }
        let since = self.lived_at.elapsed();
        if since < LIVE_EVERY && !now {
            return Ok(());
        }
        self.lived_at = Instant::now();
        for text in io.texts.iter_mut().filter(|t| t.dirty) {
            text.dirty = false;
            let mut parts = Vec::new();
            if let Some(part) = text.thought.take_part(Voice::Thought) {
                parts.push(part);
            }
            if let Some(part) = text.agent.take_part(Voice::Agent) {
                parts.push(part);
            }
            if parts.is_empty() && text.end.is_none() {
                continue;
            }
            let said = PluginFrame::Live(Live {
                message: text.message.clone(),
                at: text.at,
                first_at: text.first_at,
                parts,
                forming: None,
                end: text.end.map(|stop| LiveEnd { stop }),
            });
            self.socket
                .send(Message::text(frame(&said)))
                .map_err(|e| format!("door: {e}"))?;
        }
        io.texts.retain(|t| t.end.is_none() || t.dirty);
        Ok(())
    }

    /// The turn's notes in their order, the runtime's asks, and at the turn's end its settle.
    fn serve(&mut self, shared: &Shared, io: &mut Io) -> Served {
        let mut active_poll = true;
        loop {
            let (notes, settle) = {
                let mut inner = locked(shared);
                (std::mem::take(&mut inner.notes), inner.settle)
            };
            let had_notes = !notes.is_empty();
            if self
                .notes(shared, io, notes)
                .and_then(|()| self.owed(shared, io))
                .is_err()
            {
                return Served::Dropped;
            }
            if let Some(outcome) = settle {
                return self.settle(shared, io, outcome);
            }
            let want_active = had_notes || io.texts.iter().any(|t| t.dirty || t.end.is_none());
            if want_active != active_poll {
                active_poll = want_active;
                let _ = self
                    .socket
                    .get_ref()
                    .set_read_timeout(Some(if active_poll { POLL } else { POLL_IDLE }));
            }
            if let Some(served) = self.read(shared, io, None) {
                return served;
            }
        }
    }

    fn notes(&mut self, shared: &Shared, io: &mut Io, notes: VecDeque<Note>) -> Result<(), String> {
        for note in notes {
            match note {
                Note::Record(at) => {
                    // A message's lines, and its end, go before the record after them.
                    self.lives(io, true)?;
                    self.records(shared, Some(at))?;
                }
                Note::State => {
                    self.lives(io, true)?;
                    let state = locked(shared).state.clone();
                    self.send(&PluginFrame::State { state })?;
                }
                live @ Note::Live { .. } => io.keep(live),
            }
        }
        self.lives(io, false)
    }

    /// The says asked again while their words were held, answered once the turn took the
    /// words or let them go.
    fn owed(&mut self, shared: &Shared, io: &mut Io) -> Result<(), String> {
        if io.owed.is_empty() {
            return Ok(());
        }
        let mut answers = Vec::new();
        {
            let inner = locked(shared);
            io.owed.retain(|(ask, say)| {
                let answer = inner
                    .said
                    .iter()
                    .find(|said| said.id == *say)
                    .and_then(|said| said.answer(ask));
                answers.extend(answer.clone());
                answer.is_none()
            });
        }
        for answer in answers {
            self.socket
                .send(Message::text(answer))
                .map_err(|e| format!("door: {e}"))?;
        }
        Ok(())
    }

    /// One frame of the runtime's, or none within [`POLL`]; how the connection ended, where
    /// it did. `settle` names the settle whose answer is awaited: whether it came.
    fn read(&mut self, shared: &Shared, io: &mut Io, settle: Option<&str>) -> Option<Served> {
        match self.socket.read() {
            Ok(Message::Text(text)) => match serde_json::from_str::<RuntimeFrame>(text.as_str()) {
                Ok(RuntimeFrame::Ask(ask)) => {
                    let answer = asked(shared, io, ask)?;
                    if self.socket.send(Message::text(answer)).is_err() {
                        return Some(Served::Dropped);
                    }
                    None
                }
                Ok(RuntimeFrame::Answer { id, .. }) if Some(id.as_str()) == settle => {
                    Some(Served::Ended)
                }
                _ => None,
            },
            Ok(Message::Close(closed)) => Some(Served::Closed(
                closed.map_or(1005, |c| u16::from(c.code)),
            )),
            Ok(_) => None,
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                // A pong owed to the runtime's ping goes out here.
                self.socket.flush().err().map(|_| Served::Dropped)
            }
            Err(_) => Some(Served::Dropped),
        }
    }

    /// `settle`, up to [`SETTLE_WAIT`] for its answer, then the close with 1000.
    fn settle(&mut self, shared: &Shared, io: &mut Io, outcome: TurnState) -> Served {
        let id = uuid::Uuid::now_v7().to_string();
        let said = self
            .lives(io, true)
            .and_then(|()| self.owed(shared, io))
            .and_then(|()| {
                self.send(&PluginFrame::Settle {
                    id: id.clone(),
                    outcome: Some(outcome),
                    continued: false,
                    asked: false,
                    parked: false,
                    waiting: false,
                })
            });
        if said.is_ok() {
            let until = Instant::now() + SETTLE_WAIT;
            while Instant::now() < until {
                if self.read(shared, io, Some(&id)).is_some() {
                    break;
                }
            }
        }
        let _ = self.socket.close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "".into(),
        }));
        let until = Instant::now() + CLOSED_WITHIN;
        while Instant::now() < until {
            match self.socket.read() {
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(_) => break,
            }
        }
        Served::Ended
    }
}

/// The answer to an ask, `None` for one owed until later ([`say`]): `stop` ends the turn,
/// `force` cuts the drawing for held words, picks and compactions are refused. An id asked
/// again gets its first answer.
fn asked(shared: &Shared, io: &mut Io, ask: Ask) -> Option<String> {
    let id = ask_id(&ask).to_owned();
    let op = match &ask {
        Ask::Say {
            words, idle, throw, ..
        } => return say(shared, io, &id, words, *idle, throw.as_deref()),
        Ask::Pick { .. } => "pick",
        Ask::Stop { .. } => "stop",
        Ask::Force { .. } => "force",
        Ask::Compact { .. } => "compact",
    };
    if let Some(answer) = io.answers.get(&id) {
        return Some(answer.clone());
    }
    let answer = match ask {
        Ask::Stop { .. } => {
            shared.stop.notify_one();
            ok(&id, stopped_value(true))
        }
        Ask::Force { say, .. } => force(shared, &id, &say),
        _ => refused(
            &id,
            steery_driver_common::door::REFUSED,
            &format!("a canvas turn takes no {op} ask"),
        ),
    };
    io.answers.insert(id.clone(), answer.clone());
    io.order.push_back(id);
    if io.order.len() > ANSWERS_KEPT
        && let Some(old) = io.order.pop_front()
    {
        io.answers.remove(&old);
    }
    Some(answer)
}

/// The answer to a say. New words are held for the turn's next drawing and answered
/// `{queued_at}` at once; a say of a throw already said is that say. A say asked again while
/// its words are held is owed until the turn takes them or lets them go ([`Conn::owed`]).
fn say(
    shared: &Shared,
    io: &mut Io,
    id: &str,
    words: &str,
    idle: bool,
    throw: Option<&str>,
) -> Option<String> {
    let mut inner = locked(shared);
    if let Some(said) = inner
        .said
        .iter()
        .find(|said| said.id == id || throw.is_some() && said.throw.as_deref() == throw)
    {
        let answer = said.answer(id);
        if answer.is_none() {
            io.owed.push((id.to_owned(), said.id.clone()));
        }
        return answer;
    }
    if words.is_empty() {
        return Some(refused(
            id,
            steery_driver_common::door::REFUSED,
            "the turn remembers no say of this id",
        ));
    }
    if inner.closing || inner.settle.is_some() {
        return Some(refused(
            id,
            ENDING,
            "the canvas turn ends and takes no more words",
        ));
    }
    if idle {
        return Some(refused(
            id,
            steery_driver_common::door::HARNESS_BUSY,
            "a canvas turn draws in this session",
        ));
    }
    let queued_at = crate::transcript::now();
    inner.said.push(Said {
        id: id.to_owned(),
        throw: throw.map(str::to_owned),
        words: words.to_owned(),
        queued_at,
        taken_at: None,
        forced: false,
        let_go: false,
    });
    inner.restate();
    Some(ok(id, queued_value(queued_at)))
}

/// `force` of the say `say`: its held words cut the drawing in hand and go in next.
fn force(shared: &Shared, id: &str, say: &str) -> String {
    let held = {
        let mut inner = locked(shared);
        match inner.said.iter_mut().find(|said| said.id == say) {
            Some(said) if said.held() => {
                said.forced = true;
                true
            }
            Some(_) => false,
            None => return refused(id, steery_driver_common::door::REFUSED, "no words of that say wait here"),
        }
    };
    if held {
        shared.forced.notify_one();
    }
    ok(id, stopped_value(held))
}

fn ok(id: &str, ok: Value) -> String {
    frame(&answer_frame(id, Ok(ok)))
}

fn refused(id: &str, word: &'static str, line: &str) -> String {
    frame(&answer_frame(id, Err((word, line.to_owned()))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "steery-canvas-door-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn url_strips_embedded_token_segment() {
        let root = temp_dir("url");
        std::fs::write(
            root.join("steery.json"),
            r#"{"door":"ws://127.0.0.1:53127/t/secret123/door"}"#,
        )
        .unwrap();
        assert_eq!(url(&root).as_deref(), Some("ws://127.0.0.1:53127/door"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dial_sends_bearer_header_from_steery_config() {
        let cfg = temp_dir("cfg");
        std::fs::write(cfg.join("door-token"), "  canvas-secret-42 \n").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap_or(0);
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });

        let shared = Shared {
            inner: Mutex::new(Inner {
                records: Vec::new(),
                notes: VecDeque::new(),
                state: LiveState::default(),
                said: Vec::new(),
                closing: false,
                settle: None,
            }),
            url: format!("ws://{addr}/door"),
            steery_config: Some(cfg.clone()),
            session: "s1".into(),
            cwd: PathBuf::from("/tmp"),
            stop: Arc::new(Notify::new()),
            forced: Notify::new(),
        };
        let mut io = Io {
            texts: Vec::new(),
            answers: HashMap::new(),
            order: VecDeque::new(),
            owed: Vec::new(),
            mute: false,
        };
        let _ = dial(&shared, &mut io);
        let req = server.join().unwrap();
        assert!(
            req.lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: Bearer canvas-secret-42")),
            "expected Authorization Bearer header in upgrade request, got:\n{req}"
        );

        let _ = std::fs::remove_dir_all(&cfg);
    }
}
