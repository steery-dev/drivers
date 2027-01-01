//! Shared Steery plugin `/door` protocol support (PROTOCOL.md §4.4):
//!
//! 1. Persistent `0600` local door-token discovery and URL sanitization (`strip_url_token`,
//!    `read_token`, `bearer_header`) so command-line `argv` never carries the door secret.
//! 2. Shared kept-door protocol state (`KeptDoor`, `Said`, `SayCheck`, reply/dedup/fail/drop
//!    helpers) so Claude Code, Codex, and ACP kept doors share one tested state machine.
//! 3. Async `tokio-tungstenite` WebSocket client (`link`, `dial`, `talk`, `closed`, behind the
//!    `door-client` Cargo feature) for dialing, welcoming, streaming `LiveState`, and
//!    reconnecting with exponential backoff.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::refusal;
use steery_sdk::wire::door::{
    self, Ask, DoorCompacted, DoorSaid, DoorStopped, PluginFrame,
};
use steery_sdk::wire::harness::{LiveCall, LiveEnded, LiveSettled, LiveState, Picked};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

/// File name of the persistent `0600` local door secret inside Steery's config directory.
pub const TOKEN_FILE: &str = "door-token";
/// Door v1 refusal word when a turn runs or words wait while `idle: true` is required.
/// The runtime's door parser (`attach/door.rs`) matches `"harness-busy"` explicitly.
pub const HARNESS_BUSY: &str = "harness-busy";
/// Door v1 catch-all refusal word for an ask the door cannot fulfil.
pub const REFUSED: &str = "refused";

/// How long a dial, handshake, and welcome may take.
pub const DIAL_WITHIN: Duration = Duration::from_secs(5);
/// Shortest interval between consecutive `state` frames.
pub const STATE_EVERY: Duration = Duration::from_millis(15);
/// First wait before redialling after a drop.
pub const REDIAL_FIRST: Duration = Duration::from_millis(250);
/// Longest wait before redialling after repeated drops.
pub const REDIAL_MOST: Duration = Duration::from_secs(2);
/// Wait before redialling a runtime that does not speak this door version yet (4409).
pub const REDIAL_OLD: Duration = Duration::from_secs(5);
/// How many ask answers a kept door caches for re-asks.
pub const ANSWERS_KEPT: usize = 256;
/// How many ended calls `LiveState` keeps.
pub const ENDED_KEPT: usize = 64;
/// How many settled turns `LiveState` keeps.
pub const SETTLED_KEPT: usize = 16;

const NOT_TAKEN_LINE: &str = "the conversation let the words go before they went in";

/// Strip any `/t/<token>` path segment from a local door URL so command-line `argv` never
/// carries the door secret (even when an older staged `door` file or `STEERY_DOOR` value had it).
pub fn strip_url_token(url: &str) -> String {
    let Some(start) = url.find("/t/") else {
        return url.to_owned();
    };
    let after = &url[start + 3..];
    match after.find('/') {
        Some(slash) => format!("{}{}", &url[..start], &after[slash..]),
        None => url[..start].to_owned(),
    }
}

/// Path to `<steery_config>/door-token`, falling back to Steery's standard config directory
/// (`$STEERY_CONFIG_DIR`, `$XDG_CONFIG_HOME/steery`, or `$HOME/.config/steery`).
pub fn token_path(steery_config: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = steery_config {
        return Some(dir.join(TOKEN_FILE));
    }
    if let Some(dir) = std::env::var_os("STEERY_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join(TOKEN_FILE));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("steery").join(TOKEN_FILE));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".config/steery").join(TOKEN_FILE))
}

/// Read the trimmed persistent `0600` `door-token` secret, if present and non-empty.
pub fn read_token(steery_config: Option<&Path>) -> Option<String> {
    let path = token_path(steery_config)?;
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Format `Authorization: Bearer <token>` from the `0600` `door-token` file, if available.
pub fn bearer_header(steery_config: Option<&Path>) -> Option<String> {
    read_token(steery_config).map(|token| format!("Bearer {token}"))
}

/// Format `Authorization: Bearer <token>` for a WebSocket door `url` unless `url` already carries
/// an embedded `/t/<token>` path segment. Single source of truth for all Rust door dialers.
pub fn bearer_header_for_url(url: &str, steery_config: Option<&Path>) -> Option<String> {
    if url.contains("/t/") {
        return None;
    }
    bearer_header(steery_config)
}

/// A refusal: the refusal word and a plain-language reason.
pub type Refusal = (&'static str, String);

/// What became of a `say`'s words inside a kept door.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    /// Held here since `queued_at` for the next turn.
    Held(u64),
    /// Sent to a fresh child process whose first stdout frame has not arrived yet.
    Starting(u64),
    /// Taken into a turn at `(queued_at, taken_at)`.
    Taken(u64, u64),
    /// Starting a turn for these words failed with this refusal word and reason.
    Failed(&'static str, String),
    /// Let go unseen before going into a turn.
    Dropped,
}

/// Result of checking a `say` ask against prior say/throw state and idle constraints.
#[derive(Debug, PartialEq, Eq)]
pub enum SayCheck {
    /// Already answered or queued onto `owed`; the caller returns immediately.
    Handled,
    /// Fresh (or retried-after-failure) say ready to start, steer, or queue.
    Proceed,
}

/// The ask id carried by any [`Ask`] variant.
pub fn ask_id(ask: &Ask) -> &str {
    match ask {
        Ask::Say { id, .. }
        | Ask::Pick { id, .. }
        | Ask::Stop { id, .. }
        | Ask::Force { id, .. }
        | Ask::Compact { id, .. } => id,
    }
}

/// JSON payload for an accepted `say` taken into a turn.
pub fn taken_value(queued: u64, taken: u64) -> Value {
    json!(DoorSaid {
        queued_at: Some(queued),
        taken_at: Some(taken),
    })
}

/// JSON payload for a `say` held in the queue.
pub fn queued_value(queued: u64) -> Value {
    json!(DoorSaid {
        queued_at: Some(queued),
        taken_at: None,
    })
}

/// JSON payload for a `stop` or `force` response.
pub fn stopped_value(stopped: bool) -> Value {
    json!(DoorStopped {
        stopped,
        running: Vec::new(),
    })
}

/// JSON payload for a `compact` response.
pub fn compacted_value(from: u64) -> Value {
    json!(DoorCompacted { from, forgot: 0 })
}

/// JSON payload for a `pick` response.
pub fn picked_value(model: Option<String>, thinking: Option<String>) -> Value {
    json!(Picked { model, thinking })
}

/// Build a [`PluginFrame::Answer`] from a `Result<Value, Refusal>`.
pub fn answer_frame(id: &str, answer: Result<Value, Refusal>) -> PluginFrame {
    match answer {
        Ok(ok) => PluginFrame::Answer {
            id: id.to_owned(),
            ok: Some(ok),
            refused: None,
            error: None,
        },
        Err((word, line)) => PluginFrame::Answer {
            id: id.to_owned(),
            ok: None,
            refused: Some(word.to_owned()),
            error: Some(line),
        },
    }
}

/// Shared protocol state for kept-door driver copies (`claude-code`, `codex`, `acp-family`).
///
/// Owns say/throw deduplication, held words, owed re-asks, stop/steer deadlines, cached
/// answers, live call/settled/ended history, and the outbound door channels so every kept
/// door implements identical refusal, crash-recovery, and streaming semantics.
pub struct KeptDoor {
    pub held: Vec<(String, String)>,
    pub said: HashMap<String, Said>,
    pub throws: HashMap<String, String>,
    pub aliases: HashMap<String, String>,
    pub owed: Vec<(String, String)>,
    pub stops: Vec<(String, Instant)>,
    pub steers: Vec<(String, Instant)>,
    pub answers: VecDeque<(String, PluginFrame)>,
    pub calls: Vec<LiveCall>,
    pub ended: VecDeque<LiveEnded>,
    pub settled: VecDeque<LiveSettled>,
    pub parked: bool,
    pub ending: bool,
    live_welcomed: Arc<AtomicBool>,
    out: mpsc::UnboundedSender<String>,
    state: watch::Sender<LiveState>,
}

impl KeptDoor {
    pub fn new(
        live_welcomed: Arc<AtomicBool>,
        out: mpsc::UnboundedSender<String>,
        state: watch::Sender<LiveState>,
    ) -> Self {
        Self {
            held: Vec::new(),
            said: HashMap::new(),
            throws: HashMap::new(),
            aliases: HashMap::new(),
            owed: Vec::new(),
            stops: Vec::new(),
            steers: Vec::new(),
            answers: VecDeque::new(),
            calls: Vec::new(),
            ended: VecDeque::new(),
            settled: VecDeque::new(),
            parked: false,
            ending: false,
            live_welcomed,
            out,
            state,
        }
    }

    /// Canonical say id for `id` (following throw aliases).
    pub fn say<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map_or(id, String::as_str)
    }

    /// Whether the runtime welcomed live streaming on the active door connection.
    pub fn streams_live(&self) -> bool {
        self.live_welcomed.load(Ordering::Relaxed)
    }

    /// Serialize and enqueue one outbound door frame.
    pub fn send_frame(&self, frame: PluginFrame) {
        if let Ok(text) = serde_json::to_string(&frame) {
            let _ = self.out.send(text);
        }
    }

    /// Serialize and enqueue a batch of outbound door frames.
    pub fn send_frames(&self, frames: Vec<PluginFrame>) {
        for frame in frames {
            self.send_frame(frame);
        }
    }

    /// Publish a new [`LiveState`] snapshot if it differs from the previous one.
    pub fn publish(&self, state: LiveState) {
        self.state.send_if_modified(|sent| {
            let changed = *sent != state;
            *sent = state;
            changed
        });
    }

    /// Send an answer to `id` and cache `Ok` and `no-answer` replies for re-asks.
    pub fn reply(&mut self, id: &str, answer: Result<Value, Refusal>) {
        let kept = match &answer {
            Ok(_) => true,
            Err((word, _)) => *word == refusal::NO_ANSWER,
        };
        let frame = answer_frame(id, answer);
        if let Ok(text) = serde_json::to_string(&frame) {
            let _ = self.out.send(text);
        }
        if kept {
            self.answers.push_back((id.to_owned(), frame));
            if self.answers.len() > ANSWERS_KEPT {
                self.answers.pop_front();
            }
        }
    }

    /// If `ask` is a non-`Say` re-ask whose answer is cached, re-send the cached frame and
    /// return `true`.
    pub fn replay_cached(&self, ask: &Ask) -> bool {
        if matches!(ask, Ask::Say { .. }) {
            return false;
        }
        let id = ask_id(ask);
        if let Some((_, frame)) = self.answers.iter().find(|(kept, _)| kept == id) {
            if let Ok(text) = serde_json::to_string(frame) {
                let _ = self.out.send(text);
            }
            return true;
        }
        false
    }

    /// If this copy is ending, refuse `id` with `ending` and return `true`.
    pub fn check_ending(&mut self, id: &str) -> bool {
        if !self.ending {
            return false;
        }
        self.reply(
            id,
            Err((
                door::refusal::ENDING,
                "the copy lets the conversation go".into(),
            )),
        );
        true
    }

    /// Resolve throw deduplication, re-ask semantics, and `idle` busy checks for `Ask::Say`.
    pub fn check_say(
        &mut self,
        id: &str,
        words: &str,
        idle: bool,
        is_idle: bool,
        busy_label: &str,
        throw: Option<&str>,
    ) -> SayCheck {
        if let Some(first) = throw.and_then(|t| self.throws.get(t)).cloned()
            && first != id
        {
            self.aliases.insert(id.to_owned(), first);
        }
        let say = self.say(id).to_owned();
        match self.said.get(&say).cloned() {
            Some(Said::Taken(q, t)) => {
                self.reply(id, Ok(taken_value(q, t)));
                SayCheck::Handled
            }
            Some(Said::Held(_) | Said::Starting(_)) => {
                self.owed.push((id.to_owned(), say));
                SayCheck::Handled
            }
            Some(Said::Failed(word, why)) if words.is_empty() => {
                self.reply(id, Err((word, why)));
                SayCheck::Handled
            }
            Some(Said::Dropped) => {
                self.reply(id, Err((door::refusal::NOT_TAKEN, NOT_TAKEN_LINE.into())));
                SayCheck::Handled
            }
            None if words.is_empty() => {
                self.reply(
                    id,
                    Err((
                        REFUSED,
                        "the copy remembers no say of this id".into(),
                    )),
                );
                SayCheck::Handled
            }
            None | Some(Said::Failed(..)) if idle && !is_idle => {
                self.reply(
                    id,
                    Err((
                        HARNESS_BUSY,
                        format!("{busy_label} runs a turn of the conversation"),
                    )),
                );
                SayCheck::Handled
            }
            None | Some(Said::Failed(..)) => {
                if let Some(throw) = throw {
                    self.throws.insert(throw.to_owned(), id.to_owned());
                }
                SayCheck::Proceed
            }
        }
    }

    /// Record `ids` as taken into a turn at `at`, answering all matching `owed` re-asks and
    /// pruning resolved `steers`.
    pub fn mark_taken(&mut self, ids: &[String], at: u64) {
        for id in ids {
            let queued = match self.said.get(id) {
                Some(Said::Held(q) | Said::Starting(q)) => *q,
                _ => at,
            };
            self.said.insert(id.clone(), Said::Taken(queued, at));
        }
        self.flush_owed_taken();
        self.prune_steers_for(|state| matches!(state, Some(Said::Taken(..))));
    }

    /// Record `ids` as dispatched to a fresh child process whose first stdout frame has not
    /// confirmed startup yet.
    pub fn mark_starting(&mut self, ids: &[String], at: u64) {
        for id in ids {
            let queued = match self.said.get(id) {
                Some(Said::Held(q) | Said::Starting(q)) => *q,
                _ => at,
            };
            self.said.insert(id.clone(), Said::Starting(queued));
        }
    }

    /// Promote any `Said::Starting` entries among `ids` to `Said::Taken` at `at` and flush
    /// matching `owed` re-asks.
    pub fn confirm_starting(&mut self, ids: &[String], at: u64) {
        let mut confirmed = false;
        for id in ids {
            if let Some(Said::Starting(queued)) = self.said.get(id) {
                self.said.insert(id.clone(), Said::Taken(*queued, at));
                confirmed = true;
            }
        }
        if confirmed {
            self.flush_owed_taken();
        }
    }

    /// Transition any `Said::Starting` entries among `ids` to `Said::Dropped` and answer
    /// matching `owed` re-asks with `not-taken`. Returns `true` if any say was dropped.
    pub fn drop_starting(&mut self, ids: &[String]) -> bool {
        let mut dropped = false;
        for id in ids {
            if matches!(self.said.get(id), Some(Said::Starting(_))) {
                self.said.insert(id.clone(), Said::Dropped);
                dropped = true;
            }
        }
        if dropped {
            self.flush_owed_dropped();
        }
        dropped
    }

    /// Queue a non-steer `say` for the next turn and reply with `{queued_at}`.
    pub fn queue_say(&mut self, id: String, words: String, at: u64) {
        self.held.push((id.clone(), words));
        self.said.insert(id.clone(), Said::Held(at));
        self.reply(&id, Ok(queued_value(at)));
    }

    /// Hold a steer `say` to run immediately once the active turn interrupts, recording it on
    /// `owed` (and optionally `steers` with a fallback deadline) and clearing `parked`.
    pub fn hold_steer(&mut self, id: String, words: String, at: u64, deadline: Option<Instant>) {
        self.held.push((id.clone(), words));
        self.said.insert(id.clone(), Said::Held(at));
        self.owed.push((id.clone(), id.clone()));
        if let Some(until) = deadline {
            self.steers.push((id, until));
        }
        self.parked = false;
    }

    /// Take all held says out of the queue along with their ids.
    pub fn take_held(&mut self) -> (Vec<(String, String)>, Vec<String>) {
        let held = std::mem::take(&mut self.held);
        let ids = held.iter().map(|(id, _)| id.clone()).collect();
        (held, ids)
    }

    /// Mark `ids` as failed with `error`, clear their throw/alias/steer records, and answer
    /// all matching `owed` re-asks with `start-failed`.
    pub fn fail_says(&mut self, ids: &[String], error: &str) {
        self.fail_says_with(ids, refusal::START_FAILED, error);
    }

    /// Mark `ids` as failed with refusal `word` and `error`, clear their throw/alias/steer
    /// records, and answer all matching `owed` re-asks with `word`.
    pub fn fail_says_with(&mut self, ids: &[String], word: &'static str, error: &str) {
        for id in ids {
            self.said
                .insert(id.clone(), Said::Failed(word, error.to_owned()));
        }
        let aliases = &self.aliases;
        self.steers.retain(|(ask, _)| {
            let key = aliases.get(ask).map_or(ask.as_str(), String::as_str);
            !ids.iter().any(|id| id == key)
        });
        self.throws.retain(|_, say| !ids.contains(say));
        self.aliases.retain(|_, say| !ids.contains(say));
        for (ask, say) in std::mem::take(&mut self.owed) {
            if ids.contains(&say) {
                self.reply(&ask, Err((word, error.to_owned())));
            } else {
                self.owed.push((ask, say));
            }
        }
    }

    /// Cleanly fail all pending stops (`no-answer`) and held says (`start-failed`) after a
    /// wire/transport cancel failure.
    pub fn fail_cancel(&mut self, why: &str) {
        for (ask, _) in std::mem::take(&mut self.stops) {
            self.reply(&ask, Err((refusal::NO_ANSWER, why.to_owned())));
        }
        let held_ids: Vec<String> = std::mem::take(&mut self.held)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        if !held_ids.is_empty() {
            self.fail_says(&held_ids, why);
        }
    }

    /// Drop all held words unseen: mark them `Said::Dropped`, answer matching `owed` re-asks
    /// with `not-taken`, and prune their `steers`.
    pub fn drop_held(&mut self) {
        for (id, _) in std::mem::take(&mut self.held) {
            self.said.insert(id, Said::Dropped);
        }
        self.flush_owed_dropped();
        self.prune_steers_for(|state| matches!(state, Some(Said::Dropped)));
    }

    /// Answer every pending `stop` / `force` ask with `DoorStopped { stopped, running: [] }`.
    pub fn resolve_stops(&mut self, stopped: bool) {
        let answer = stopped_value(stopped);
        for (ask, _) in std::mem::take(&mut self.stops) {
            self.reply(&ask, Ok(answer.clone()));
        }
    }

    /// Earliest deadline among pending `stops` and `steers`.
    pub fn next_wait_deadline(&self) -> Option<Instant> {
        self.stops
            .iter()
            .chain(self.steers.iter())
            .map(|(_, at)| *at)
            .min()
    }

    /// Expire timed-out `stops` (`no-answer`) and `steers` (`{queued_at}` fallback).
    pub fn expire_waits(&mut self) {
        let now = Instant::now();
        let (late, waits): (Vec<_>, Vec<_>) = std::mem::take(&mut self.stops)
            .into_iter()
            .partition(|(_, at)| *at <= now);
        self.stops = waits;
        for (ask, _) in late {
            self.reply(&ask, Err((refusal::NO_ANSWER, "a turn still runs".into())));
        }
        let (late_steers, wait_steers): (Vec<_>, Vec<_>) = std::mem::take(&mut self.steers)
            .into_iter()
            .partition(|(_, at)| *at <= now);
        self.steers = wait_steers;
        for (ask, _) in late_steers {
            self.owed.retain(|(owed_ask, _)| owed_ask != &ask);
            if let Some(Said::Held(at)) = self.said.get(self.say(&ask)).cloned() {
                self.reply(&ask, Ok(queued_value(at)));
            }
        }
    }

    /// Promote a held `say_id` to the front of `self.held` and clear `self.parked`.
    /// Returns `true` if promoted; if not held, replies to `ask_id` (`stopped: false` if
    /// already taken/starting, else `refused`) and returns `false`.
    pub fn promote_forced(&mut self, ask_id: &str, say_id: &str) -> bool {
        let say = self.say(say_id).to_owned();
        let Some(at) = self.held.iter().position(|(held, _)| *held == say) else {
            let answer = match self.said.get(&say) {
                Some(Said::Taken(..) | Said::Starting(..)) => Ok(stopped_value(false)),
                _ => Err((REFUSED, "no words of that say wait here".into())),
            };
            self.reply(ask_id, answer);
            return false;
        };
        let forced = self.held.remove(at);
        self.held.insert(0, forced);
        self.parked = false;
        true
    }

    /// Record a finished tool call in the bounded `ended` ring.
    pub fn push_ended(&mut self, ended: LiveEnded) {
        self.ended.push_back(ended);
        if self.ended.len() > ENDED_KEPT {
            self.ended.pop_front();
        }
    }

    /// Record a settled turn in the bounded `settled` ring.
    pub fn push_settled(&mut self, settled: LiveSettled) {
        self.settled.push_back(settled);
        if self.settled.len() > SETTLED_KEPT {
            self.settled.pop_front();
        }
    }

    fn flush_owed_taken(&mut self) {
        for (ask, say) in std::mem::take(&mut self.owed) {
            match self.said.get(&say) {
                Some(Said::Taken(q, t)) => {
                    let answer = taken_value(*q, *t);
                    self.reply(&ask, Ok(answer));
                }
                _ => self.owed.push((ask, say)),
            }
        }
    }

    fn flush_owed_dropped(&mut self) {
        for (ask, say) in std::mem::take(&mut self.owed) {
            match self.said.get(&say) {
                Some(Said::Dropped) => {
                    self.reply(&ask, Err((door::refusal::NOT_TAKEN, NOT_TAKEN_LINE.into())));
                }
                _ => self.owed.push((ask, say)),
            }
        }
    }

    fn prune_steers_for(&mut self, drop_when: impl Fn(Option<&Said>) -> bool) {
        let aliases = &self.aliases;
        let said = &self.said;
        self.steers.retain(|(ask, _)| {
            let key = aliases.get(ask).map_or(ask.as_str(), String::as_str);
            !drop_when(said.get(key))
        });
    }
}

#[cfg(feature = "door-client")]
mod client {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use futures_util::{SinkExt, StreamExt};
    use steery_sdk::wire::door::{self, Ask, DoorMode, PluginFrame, RuntimeFrame};
    use steery_sdk::wire::harness::LiveState;
    use tokio::net::TcpStream;
    use tokio::sync::{mpsc, watch};
    use tokio::time::Instant;
    use tokio_tungstenite::WebSocketStream;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::{
        DIAL_WITHIN, REDIAL_FIRST, REDIAL_MOST, REDIAL_OLD, STATE_EVERY, bearer_header_for_url,
    };

    /// What the WebSocket link heard from the runtime over the door.
    pub enum Heard {
        Ask(Ask),
        /// The runtime closed the door permanently (4400 or 4410).
        Gone(String),
    }

    /// Identity announced in `PluginFrame::Hello`.
    pub struct Hello {
        pub harness: String,
        pub session: String,
        pub cwd: PathBuf,
    }

    /// How one WebSocket door connection ended.
    #[derive(Debug, PartialEq, Eq)]
    pub enum Closed {
        /// The copy closed it cleanly when `outgoing` dropped.
        Ours,
        /// The runtime will not take this copy again (4400, 4410).
        Never(String),
        /// The runtime does not speak this door version yet (4409).
        Later,
        /// Any other disconnect, before or after a welcome.
        Dropped { welcomed: bool },
    }

    /// Hold the door to the runtime at `url`: dial, send `Hello`, pass asks in and frames out,
    /// stream throttled `LiveState`, and redial with backoff until `outgoing` drops or the
    /// runtime closes permanently.
    pub async fn link(
        url: String,
        steery_config: Option<PathBuf>,
        hello: Hello,
        mut state: watch::Receiver<LiveState>,
        mut outgoing: mpsc::UnboundedReceiver<String>,
        told: mpsc::UnboundedSender<Heard>,
        live_welcomed: Arc<AtomicBool>,
    ) {
        let mut wait = REDIAL_FIRST;
        loop {
            if let Some(socket) = dial(&url, steery_config.as_deref()).await {
                match talk(
                    socket,
                    &hello,
                    &mut state,
                    &mut outgoing,
                    &told,
                    &live_welcomed,
                )
                .await
                {
                    Closed::Ours => return,
                    Closed::Never(why) => {
                        let _ = told.send(Heard::Gone(why));
                        return;
                    }
                    Closed::Later => wait = REDIAL_OLD,
                    Closed::Dropped { welcomed: true } => wait = REDIAL_FIRST,
                    Closed::Dropped { welcomed: false } => {}
                }
            }
            let pause = tokio::time::sleep(wait);
            tokio::pin!(pause);
            loop {
                tokio::select! {
                    () = &mut pause => break,
                    frame = outgoing.recv() => if frame.is_none() { return; },
                }
            }
            wait = if wait != REDIAL_OLD {
                (wait * 2).min(REDIAL_MOST)
            } else {
                REDIAL_FIRST
            };
        }
    }

    /// Dial a loopback `ws://` door URL, attaching the `0600` `door-token` bearer header when
    /// the URL carries no `/t/` token segment.
    pub async fn dial(
        url: &str,
        steery_config: Option<&Path>,
    ) -> Option<WebSocketStream<TcpStream>> {
        let authority = url.strip_prefix("ws://")?.split('/').next()?;
        let mut request = url.into_client_request().ok()?;
        if let Some(bearer) = bearer_header_for_url(url, steery_config)
            && let Ok(value) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&bearer)
        {
            request.headers_mut().insert(
                tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
                value,
            );
        }
        let stream = tokio::time::timeout(DIAL_WITHIN, TcpStream::connect(authority))
            .await
            .ok()?
            .ok()?;
        let _ = stream.set_nodelay(true);
        let (socket, _) = tokio::time::timeout(
            DIAL_WITHIN,
            tokio_tungstenite::client_async(request, stream),
        )
        .await
        .ok()?
        .ok()?;
        Some(socket)
    }

    /// Classify a WebSocket close frame into a reconnect policy.
    pub fn closed(frame: Option<CloseFrame>, welcomed: bool) -> Closed {
        match frame.map(|f| (u16::from(f.code), f.reason.to_string())) {
            Some((4400, why)) => Closed::Never(format!("4400 {why}")),
            Some((4410, why)) => Closed::Never(format!("4410 {why}")),
            Some((4409, _)) => Closed::Later,
            _ => Closed::Dropped { welcomed },
        }
    }

    /// Speak door v1 on one connected socket until it ends.
    pub async fn talk(
        socket: WebSocketStream<TcpStream>,
        hello: &Hello,
        state: &mut watch::Receiver<LiveState>,
        outgoing: &mut mpsc::UnboundedReceiver<String>,
        told: &mpsc::UnboundedSender<Heard>,
        live_welcomed: &AtomicBool,
    ) -> Closed {
        let (mut sink, mut source) = socket.split();
        let mut hello_state = state.borrow_and_update().clone();
        hello_state.strip_call_details();
        let frame = PluginFrame::Hello {
            door: door::DOOR,
            harness: hello.harness.clone(),
            pid: std::process::id(),
            session_id: hello.session.clone(),
            mode: DoorMode::Rpc,
            lead: None,
            state: Some(hello_state),
            cwd: Some(hello.cwd.clone()),
        };
        if send(&mut sink, &frame).await.is_err() {
            return Closed::Dropped { welcomed: false };
        }
        let welcome = tokio::time::timeout(DIAL_WITHIN, async {
            loop {
                match source.next().await {
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(RuntimeFrame::Welcome {
                            door,
                            entries,
                            live,
                            call_details,
                            ..
                        }) = serde_json::from_str::<RuntimeFrame>(text.as_str())
                        {
                            return Ok((door == door::DOOR, entries.is_some(), live, call_details));
                        }
                    }
                    Some(Ok(Message::Close(frame))) => return Err(closed(frame, false)),
                    Some(Ok(_)) => {}
                    _ => return Err(Closed::Dropped { welcomed: false }),
                }
            }
        })
        .await;
        let (speaks, entries, live, call_details) = match welcome {
            Ok(Ok(w)) => w,
            Ok(Err(c)) => return c,
            Err(_) => return Closed::Dropped { welcomed: false },
        };
        live_welcomed.store(speaks && live, Ordering::Relaxed);
        if speaks && entries {
            let lost = PluginFrame::Lost {
                why: "the copy keeps no records: the harness's transcript has them".into(),
            };
            if send(&mut sink, &lost).await.is_err() {
                return Closed::Dropped { welcomed: true };
            }
        }
        let mut sent_at: Option<Instant> = None;
        let mut state_dirty = speaks;
        let mut watching = speaks;
        if speaks {
            state.mark_changed();
        }
        loop {
            let state_due = async {
                match (state_dirty, sent_at) {
                    (true, Some(at)) => tokio::time::sleep_until(at + STATE_EVERY).await,
                    (true, None) => {}
                    (false, _) => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                frame = outgoing.recv() => match frame {
                    Some(text) if speaks => {
                        if sink.send(Message::text(text)).await.is_err() {
                            return Closed::Dropped { welcomed: true };
                        }
                    }
                    Some(_) => {}
                    None => {
                        let close = CloseFrame { code: CloseCode::Normal, reason: "".into() };
                        let _ = sink.send(Message::Close(Some(close))).await;
                        let _ = sink.close().await;
                        return Closed::Ours;
                    }
                },
                message = source.next() => match message {
                    Some(Ok(Message::Text(text))) if speaks => {
                        if let Ok(RuntimeFrame::Ask(ask)) =
                            serde_json::from_str::<RuntimeFrame>(text.as_str())
                        {
                            let _ = told.send(Heard::Ask(ask));
                        }
                    }
                    Some(Ok(Message::Close(frame))) => return closed(frame, true),
                    Some(Ok(_)) => {}
                    _ => return Closed::Dropped { welcomed: true },
                },
                changed = state.changed(), if watching && !state_dirty => {
                    if changed.is_err() {
                        watching = false;
                        continue;
                    }
                    state_dirty = true;
                }
                () = state_due => {
                    state_dirty = false;
                    while let Ok(text) = outgoing.try_recv() {
                        if speaks && sink.send(Message::text(text)).await.is_err() {
                            return Closed::Dropped { welcomed: true };
                        }
                    }
                    let mut next_state = state.borrow_and_update().clone();
                    if !call_details {
                        next_state.strip_call_details();
                    }
                    let frame = PluginFrame::State { state: next_state };
                    if send(&mut sink, &frame).await.is_err() {
                        return Closed::Dropped { welcomed: true };
                    }
                    sent_at = Some(Instant::now());
                }
            }
        }
    }

    async fn send(
        sink: &mut futures_util::stream::SplitSink<WebSocketStream<TcpStream>, Message>,
        frame: &PluginFrame,
    ) -> Result<(), ()> {
        let text = serde_json::to_string(frame).map_err(drop)?;
        sink.send(Message::text(text)).await.map_err(drop)
    }
}

#[cfg(feature = "door-client")]
pub use client::{Closed, Heard, Hello, closed, dial, link, talk};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_url_token_removes_token_segment() {
        assert_eq!(
            strip_url_token("ws://127.0.0.1:53127/t/secret123/door"),
            "ws://127.0.0.1:53127/door"
        );
        assert_eq!(
            strip_url_token("ws://127.0.0.1:53127/door"),
            "ws://127.0.0.1:53127/door"
        );
        assert_eq!(
            strip_url_token("http://127.0.0.1:53127/t/secret123"),
            "http://127.0.0.1:53127"
        );
    }

    #[test]
    fn read_token_loads_and_trims_config_dir_file() {
        let dir =
            std::env::temp_dir().join(format!("steery-door-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_token(Some(&dir)), None);
        std::fs::write(dir.join(TOKEN_FILE), "  abc123def  \n").unwrap();
        assert_eq!(read_token(Some(&dir)).as_deref(), Some("abc123def"));
        assert_eq!(
            bearer_header(Some(&dir)).as_deref(),
            Some("Bearer abc123def")
        );
        assert_eq!(
            bearer_header_for_url("ws://127.0.0.1:53127/door", Some(&dir)).as_deref(),
            Some("Bearer abc123def")
        );
        assert_eq!(
            bearer_header_for_url("ws://127.0.0.1:53127/t/old/door", Some(&dir)),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kept_door_fails_says_and_clears_throws_aliases_and_owed() {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (state_tx, _state_rx) = watch::channel(LiveState::default());
        let mut door = KeptDoor::new(Arc::new(AtomicBool::new(false)), out_tx, state_tx);

        assert_eq!(
            door.check_say("s1", "hello", false, true, "Codex", Some("th-1")),
            SayCheck::Proceed
        );
        door.hold_steer("s1".into(), "hello".into(), 100, None);
        // Re-ask with same throw aliases to s1 and queues on owed.
        assert_eq!(
            door.check_say("s2", "", false, false, "Codex", Some("th-1")),
            SayCheck::Handled
        );
        assert_eq!(door.owed.len(), 2);

        door.fail_says(&["s1".to_owned()], "boom");
        assert!(door.throws.is_empty());
        assert!(door.aliases.is_empty());
        assert!(door.owed.is_empty());
        assert_eq!(
            door.said.get("s1"),
            Some(&Said::Failed(refusal::START_FAILED, "boom".to_owned()))
        );

        let mut replies = Vec::new();
        while let Ok(raw) = out_rx.try_recv() {
            replies.push(serde_json::from_str::<PluginFrame>(&raw).unwrap());
        }
        assert_eq!(replies.len(), 2);
        for frame in replies {
            let PluginFrame::Answer { refused, error, .. } = frame else {
                panic!("expected answer");
            };
            assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
            assert_eq!(error.as_deref(), Some("boom"));
        }

        // Classifying a failure as `gone` preserves `refusal::GONE` for both owed waiters
        // and subsequent status re-asks (`words.is_empty()`).
        door.hold_steer("s3".into(), "again".into(), 200, None);
        door.fail_says_with(&["s3".to_owned()], refusal::GONE, "session not found");
        assert_eq!(
            door.check_say("s3", "", false, true, "Codex", None),
            SayCheck::Handled
        );
        for _ in 0..2 {
            let frame: PluginFrame = serde_json::from_str(&out_rx.try_recv().unwrap()).unwrap();
            let PluginFrame::Answer { refused, error, .. } = frame else {
                panic!("expected gone answer");
            };
            assert_eq!(refused.as_deref(), Some(refusal::GONE));
            assert_eq!(error.as_deref(), Some("session not found"));
        }
    }

    #[test]
    fn kept_door_drop_held_and_fail_cancel_answer_waiters() {
        let (out_tx, mut out_rx) = mpsc::unbounded_channel();
        let (state_tx, _state_rx) = watch::channel(LiveState::default());
        let mut door = KeptDoor::new(Arc::new(AtomicBool::new(false)), out_tx, state_tx);

        door.stops.push(("stop-1".into(), Instant::now()));
        door.hold_steer("steer-1".into(), "go".into(), 50, None);
        door.fail_cancel("broken pipe");
        assert!(door.stops.is_empty());
        assert!(door.held.is_empty());
        assert!(door.owed.is_empty());

        let first: PluginFrame = serde_json::from_str(&out_rx.try_recv().unwrap()).unwrap();
        let second: PluginFrame = serde_json::from_str(&out_rx.try_recv().unwrap()).unwrap();
        assert!(matches!(
            first,
            PluginFrame::Answer { ref id, ref refused, .. }
                if id == "stop-1" && refused.as_deref() == Some(refusal::NO_ANSWER)
        ));
        assert!(matches!(
            second,
            PluginFrame::Answer { ref id, ref refused, .. }
                if id == "steer-1" && refused.as_deref() == Some(refusal::START_FAILED)
        ));
    }
}
