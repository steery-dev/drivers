//! A kept Claude Code turn behind Steery's plugin door (`Stdin::Held`, PROTOCOL.md §4.4):
//! keeps one warm `claude -p --input-format stream-json --output-format stream-json` process
//! alive across turns under `BareTools::None` (`--tools ""`, zero MCP servers, no
//! `CLAUDE.md` or auto-memory), streams `stream_event` text and thinking deltas over
//! `PluginFrame::Live` at 16 ms cadence, persists the Claude Code transcript so `--resume`
//! survives model switches or process restarts, and answers `Ask::Say`, `Ask::Pick`,
//! `Ask::Stop`, `Ask::Force`, and `Ask::Compact`.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use steery_driver_common::live::LiveStream;
use steery_sdk::refusal;
use steery_sdk::start::{AsyncChild, Command, Stdio};
use steery_sdk::wire::door::{
    self, Ask, DoorCompacted, DoorMode, DoorSaid, DoorStopped, LiveStop, PluginFrame, RuntimeFrame,
};
use steery_sdk::wire::harness::{Act, LiveRetry, LiveSettled, LiveState, LiveTurn, Picked, Voice};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::net::unix::pipe::{Receiver, Sender};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::turn::{BARE_ENV, Turn, efforts};

const DIAL_WITHIN: Duration = Duration::from_secs(5);
const STATE_EVERY: Duration = Duration::from_millis(15);
const REDIAL_FIRST: Duration = Duration::from_millis(250);
const REDIAL_MOST: Duration = Duration::from_secs(2);
const REDIAL_OLD: Duration = Duration::from_secs(5);
const ANSWERS_KEPT: usize = 256;
const SETTLED_KEPT: usize = 16;
const STDERR_KEPT: usize = 20;
const STDERR_SAID: usize = 3;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

struct ClaudeChild {
    child: AsyncChild,
    stdin: Sender,
    out: Lines<BufReader<Receiver>>,
    err: Arc<Mutex<VecDeque<String>>>,
}

struct ChildSpec {
    binary: PathBuf,
    cwd: PathBuf,
    reads: Vec<PathBuf>,
    system: Option<String>,
    act: Act,
    source_id: Option<String>,
    session_id: String,
    has_transcript: bool,
    model: Option<String>,
    thinking: Option<String>,
}

impl ClaudeChild {
    fn spawn(spec: &ChildSpec) -> Result<Self, String> {
        let mut command = Command::new(&spec.binary);
        for (name, _) in std::env::vars_os() {
            if let Some(name) = name.to_str()
                && (matches!(
                    name,
                    "STEERY_LEAD" | "STEERY_STARTED" | "OMPCODE" | "CLAUDECODE"
                ) || name.starts_with("PI_"))
            {
                command.env_remove(name);
            }
        }
        for (key, value) in BARE_ENV {
            command.env(key, value);
        }
        command.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--disable-slash-commands",
            "--tools",
            "",
        ]);
        if spec.has_transcript {
            command.args(["--resume", &spec.session_id]);
        } else if spec.act == Act::Fork
            && let Some(source) = spec.source_id.as_deref()
        {
            command.args([
                "--resume",
                source,
                "--fork-session",
                "--session-id",
                &spec.session_id,
            ]);
        } else {
            command.args(["--session-id", &spec.session_id]);
        }
        if let Some(system) = spec.system.as_deref().filter(|s| !s.is_empty()) {
            command.args(["--system-prompt", system]);
        }
        for folder in &spec.reads {
            if let Some(text) = folder.to_str() {
                command.args(["--add-dir", text]);
            }
        }
        if let Some(model) = spec.model.as_deref() {
            command.args(["--model", model]);
        }
        match spec.thinking.as_deref() {
            Some(effort)
                if spec
                    .model
                    .as_deref()
                    .is_none_or(|model| !efforts(model).is_empty()) =>
            {
                command.args(["--effort", effort]);
            }
            Some(_) => {}
            None => {
                command.args(["--settings", r#"{"alwaysThinkingEnabled":false}"#]);
                command.env("MAX_THINKING_TOKENS", "0");
            }
        }
        command
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command
            .spawn_async()
            .map_err(|e| format!("Claude Code did not start: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("Claude Code gave no pipes".into());
        };
        let err = Arc::new(Mutex::new(VecDeque::new()));
        tokio::spawn({
            let err = Arc::clone(&err);
            async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let mut kept = err.lock().unwrap_or_else(PoisonError::into_inner);
                    kept.push_back(line);
                    if kept.len() > STDERR_KEPT {
                        kept.pop_front();
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            out: BufReader::new(stdout).lines(),
            err,
        })
    }

    async fn send_user(&mut self, words: &str) -> Result<(), String> {
        let line = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": words,
            }
        });
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("Claude Code took no message: {e}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|e| format!("Claude Code flush failed: {e}"))
    }

    fn stderr_tail(&self) -> String {
        let kept = self.err.lock().unwrap_or_else(PoisonError::into_inner);
        let skip = kept.len().saturating_sub(STDERR_SAID);
        kept.iter()
            .skip(skip)
            .cloned()
            .collect::<Vec<_>>()
            .join(" | ")
    }

    async fn kill(mut self) {
        let _ = self.child.kill().await;
        let _ = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await;
    }

    async fn exit_words(mut self) -> String {
        let status = tokio::time::timeout(Duration::from_secs(1), self.child.wait())
            .await
            .ok()
            .and_then(Result::ok);
        tokio::time::sleep(Duration::from_millis(30)).await;
        let said = self.stderr_tail();
        match (said.is_empty(), status) {
            (false, _) => said,
            (true, Some(status)) => format!("{status}"),
            (true, None) => "Claude Code closed its output".into(),
        }
    }
}

struct ActiveTurn {
    began_at: u64,
    says: Vec<String>,
    saw_stream_delta: bool,
    stop_reason: Option<String>,
    retry: Option<LiveRetry>,
    live: LiveStream,
}

#[derive(Clone, Copy)]
enum Said {
    Held(u64),
    Taken(u64, u64),
    Dropped,
}

enum Heard {
    Ask(Ask),
    Gone(String),
}

struct Hello {
    session: String,
    cwd: PathBuf,
}

enum Closed {
    Ours,
    Never(String),
    Later,
    Dropped { welcomed: bool },
}

struct Copy {
    spec: ChildSpec,
    child: Option<ClaudeChild>,
    child_dirty: bool,
    turn_seq: u64,
    began: u64,
    turn: Option<ActiveTurn>,
    held: Vec<(String, String)>,
    said: HashMap<String, Said>,
    throws: HashMap<String, String>,
    aliases: HashMap<String, String>,
    owed: Vec<(String, String)>,
    answers: VecDeque<(String, PluginFrame)>,
    settled: VecDeque<LiveSettled>,
    parked: bool,
    ending: bool,
    live_welcomed: Arc<AtomicBool>,
    out: mpsc::UnboundedSender<String>,
    state: watch::Sender<LiveState>,
}

impl Copy {
    fn new(
        spec: ChildSpec,
        child: Option<ClaudeChild>,
        began: u64,
        live_welcomed: Arc<AtomicBool>,
        out: mpsc::UnboundedSender<String>,
        state: watch::Sender<LiveState>,
    ) -> Self {
        Self {
            spec,
            child,
            child_dirty: false,
            turn_seq: 0,
            began,
            turn: None,
            held: Vec::new(),
            said: HashMap::new(),
            throws: HashMap::new(),
            aliases: HashMap::new(),
            owed: Vec::new(),
            answers: VecDeque::new(),
            settled: VecDeque::new(),
            parked: false,
            ending: false,
            live_welcomed,
            out,
            state,
        }
    }

    fn idle(&self) -> bool {
        self.turn.is_none() && self.held.is_empty()
    }

    fn say<'a>(&'a self, id: &'a str) -> &'a str {
        self.aliases.get(id).map_or(id, String::as_str)
    }

    fn streams_live(&self) -> bool {
        self.live_welcomed.load(Ordering::Relaxed)
    }

    fn send_frame(&self, frame: PluginFrame) {
        if let Ok(text) = serde_json::to_string(&frame) {
            let _ = self.out.send(text);
        }
    }

    fn live_flush_at(&self) -> Option<Instant> {
        self.streams_live()
            .then(|| {
                self.turn
                    .as_ref()
                    .and_then(|t| t.live.next_flush_at())
                    .map(Instant::from_std)
            })
            .flatten()
    }

    fn flush_live(&mut self) {
        if !self.streams_live() {
            return;
        }
        let frame = self
            .turn
            .as_mut()
            .and_then(|t| t.live.flush(now_ms(), std::time::Instant::now()));
        if let Some(frame) = frame {
            self.send_frame(frame);
        }
    }

    fn publish(&self) {
        let state = LiveState {
            turn: self.turn.as_ref().map(|t| LiveTurn {
                began_at: t.began_at,
                says: t.says.clone(),
            }),
            idle: Some(self.idle()),
            pending: (!self.held.is_empty()).then_some(true),
            typing: Some(false),
            retrying: self.turn.as_ref().is_some_and(|t| t.retry.is_some()),
            retry: self.turn.as_ref().and_then(|t| t.retry.clone()),
            model: self.spec.model.clone(),
            thinking: self.spec.thinking.clone(),
            settled: self.settled.iter().cloned().collect(),
            ..LiveState::default()
        };
        self.state.send_if_modified(|sent| {
            let changed = *sent != state;
            *sent = state;
            changed
        });
    }

    fn reply(&mut self, id: &str, answer: Result<Value, (&'static str, String)>) {
        let kept = match &answer {
            Ok(_) => true,
            Err((word, _)) => *word == refusal::NO_ANSWER,
        };
        let frame = match answer {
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
        };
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

    fn taken(queued: u64, taken: u64) -> Value {
        json!(DoorSaid {
            queued_at: Some(queued),
            taken_at: Some(taken),
        })
    }

    async fn respawn_child(&mut self) -> Result<(), String> {
        if let Some(old) = self.child.take() {
            old.kill().await;
        }
        self.child = Some(ClaudeChild::spawn(&self.spec)?);
        self.child_dirty = false;
        Ok(())
    }

    async fn ensure_child(&mut self) -> Result<&mut ClaudeChild, String> {
        if self.child.is_none() || self.child_dirty {
            self.respawn_child().await?;
        }
        Ok(self.child.as_mut().expect("child spawned"))
    }

    async fn start_turn(&mut self, says: Vec<(String, String)>) -> Result<(), String> {
        let words = says
            .iter()
            .map(|(_, w)| w.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let sent = {
            let child = self.ensure_child().await?;
            child.send_user(&words).await
        };
        if sent.is_err() {
            self.respawn_child().await?;
            self.child
                .as_mut()
                .expect("child respawned")
                .send_user(&words)
                .await?;
        }
        self.turn_seq += 1;
        let at = now_ms();
        let ids: Vec<String> = says.into_iter().map(|(id, _)| id).collect();
        for id in &ids {
            let queued = match self.said.get(id) {
                Some(Said::Held(q)) => *q,
                _ => at,
            };
            self.said.insert(id.clone(), Said::Taken(queued, at));
        }
        for (ask, say) in std::mem::take(&mut self.owed) {
            match self.said.get(&say) {
                Some(Said::Taken(q, t)) => {
                    let answer = Self::taken(*q, *t);
                    self.reply(&ask, Ok(answer));
                }
                _ => self.owed.push((ask, say)),
            }
        }
        self.turn = Some(ActiveTurn {
            began_at: at,
            says: ids,
            saw_stream_delta: false,
            stop_reason: None,
            retry: None,
            live: LiveStream::new(format!("claude-{}-{}", self.spec.session_id, self.turn_seq)),
        });
        self.parked = false;
        self.publish();
        Ok(())
    }

    async fn abort_turn(&mut self) -> bool {
        let Some(mut turn) = self.turn.take() else {
            return false;
        };
        if let Some(child) = self.child.take() {
            child.kill().await;
        }
        let at = now_ms();
        if self.streams_live()
            && let Some(frame) = turn
                .live
                .finish(LiveStop::Aborted, at, std::time::Instant::now())
        {
            self.send_frame(frame);
        }
        self.settled.push_back(LiveSettled {
            began_at: turn.began_at,
            at,
            says: turn.says,
            failed: false,
            error: None,
        });
        if self.settled.len() > SETTLED_KEPT {
            self.settled.pop_front();
        }
        self.publish();
        true
    }

    fn drop_held(&mut self) {
        for (id, _) in std::mem::take(&mut self.held) {
            self.said.insert(id, Said::Dropped);
        }
        for (ask, say) in std::mem::take(&mut self.owed) {
            let line = "the conversation let the words go before they went in".to_owned();
            match self.said.get(&say) {
                Some(Said::Dropped) => self.reply(&ask, Err((door::refusal::NOT_TAKEN, line))),
                _ => self.owed.push((ask, say)),
            }
        }
    }

    async fn end(&mut self) {
        self.ending = true;
        self.drop_held();
        let _ = self.abort_turn().await;
        if let Some(child) = self.child.take() {
            child.kill().await;
        }
        self.publish();
    }

    async fn child_line(&mut self, line: String) -> Result<(), String> {
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            return Ok(());
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("system") if frame.get("subtype").and_then(Value::as_str) == Some("api_retry") => {
                if let Some(turn) = self.turn.as_mut() {
                    let attempt = frame
                        .get("attempt")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(1);
                    let of = frame
                        .get("max_retries")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok());
                    let status = frame.get("error_status").and_then(Value::as_u64);
                    let err_text = frame.get("error").and_then(Value::as_str).unwrap_or("api_retry");
                    let error = Some(match status {
                        Some(code) => format!("{err_text} (HTTP {code})"),
                        None => err_text.to_owned(),
                    });
                    turn.retry = Some(LiveRetry { attempt, of, error });
                    self.publish();
                }
            }
            Some("stream_event") => {
                if let Some(turn) = self.turn.as_mut()
                    && turn.retry.take().is_some()
                {
                    self.publish();
                }
                let Some(event) = frame.get("event").filter(|v| v.is_object()) else {
                    return Ok(());
                };
                self.handle_stream_event(event);
            }
            Some("assistant") => {
                if let Some(message) = frame.get("message").filter(|v| v.is_object()) {
                    self.handle_assistant(message);
                }
            }
            Some("result") => {
                self.finish_result(&frame).await?;
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_stream_event(&mut self, event: &Value) {
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(id) = event.pointer("/message/id").and_then(Value::as_str)
                    && let Some(turn) = self.turn.as_mut()
                {
                    turn.live.set_message(id);
                }
            }
            Some("content_block_delta") => {
                let Some(delta) = event.get("delta") else {
                    return;
                };
                let (voice, text) = match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => (
                        Voice::Agent,
                        delta.get("text").and_then(Value::as_str).unwrap_or(""),
                    ),
                    Some("thinking_delta") => (
                        Voice::Thought,
                        delta.get("thinking").and_then(Value::as_str).unwrap_or(""),
                    ),
                    _ => return,
                };
                if text.is_empty() {
                    return;
                }
                let frame = self.turn.as_mut().and_then(|turn| {
                    turn.saw_stream_delta = true;
                    turn.live
                        .push(voice, text, now_ms(), std::time::Instant::now())
                });
                if self.streams_live()
                    && let Some(frame) = frame
                {
                    self.send_frame(frame);
                }
            }
            Some("message_delta") => {
                if let Some(reason) = event.pointer("/delta/stop_reason").and_then(Value::as_str)
                    && let Some(turn) = self.turn.as_mut()
                {
                    turn.stop_reason = Some(reason.to_owned());
                }
            }
            _ => {}
        }
    }

    fn handle_assistant(&mut self, message: &Value) {
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        if let Some(id) = message.get("id").and_then(Value::as_str) {
            turn.live.set_message(id);
        }
        if turn.saw_stream_delta {
            return;
        }
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        let mut frames = Vec::new();
        for part in parts {
            let (voice, text) = match part.get("type").and_then(Value::as_str) {
                Some("text") => (
                    Voice::Agent,
                    part.get("text").and_then(Value::as_str).unwrap_or(""),
                ),
                Some("thinking") => (
                    Voice::Thought,
                    part.get("thinking").and_then(Value::as_str).unwrap_or(""),
                ),
                _ => continue,
            };
            if !text.is_empty()
                && let Some(frame) =
                    turn.live
                        .push(voice, text, now_ms(), std::time::Instant::now())
            {
                frames.push(frame);
            }
        }
        if self.streams_live() {
            for frame in frames {
                self.send_frame(frame);
            }
        }
    }

    async fn finish_result(&mut self, frame: &Value) -> Result<(), String> {
        let Some(mut turn) = self.turn.take() else {
            return Ok(());
        };
        let is_error = frame.get("is_error").and_then(Value::as_bool) == Some(true)
            || frame
                .get("subtype")
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("error"));
        let error = is_error.then(|| {
            [
                frame.get("result").and_then(Value::as_str),
                frame.get("subtype").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
            .unwrap_or("the turn failed")
            .to_owned()
        });
        let stop = if is_error {
            LiveStop::Error
        } else if turn.stop_reason.as_deref() == Some("max_tokens") {
            LiveStop::Length
        } else {
            LiveStop::Stop
        };
        if !is_error {
            self.spec.has_transcript = true;
        }
        let at = now_ms();
        if self.streams_live()
            && let Some(live_frame) = turn.live.finish(stop, at, std::time::Instant::now())
        {
            self.send_frame(live_frame);
        }
        self.settled.push_back(LiveSettled {
            began_at: turn.began_at,
            at,
            says: turn.says,
            failed: is_error,
            error,
        });
        if self.settled.len() > SETTLED_KEPT {
            self.settled.pop_front();
        }
        if self.child_dirty && !self.ending {
            let _ = self.respawn_child().await;
        }
        if self.parked || self.ending {
            self.drop_held();
        } else if !self.held.is_empty() {
            let held = std::mem::take(&mut self.held);
            self.start_turn(held).await?;
        }
        self.publish();
        Ok(())
    }

    async fn child_eof(&mut self) -> Result<(), String> {
        let why = match self.child.take() {
            Some(child) => child.exit_words().await,
            None => "Claude Code closed its output".into(),
        };
        if let Some(mut turn) = self.turn.take() {
            let at = now_ms();
            if self.streams_live()
                && let Some(frame) =
                    turn.live
                        .finish(LiveStop::Error, at, std::time::Instant::now())
            {
                self.send_frame(frame);
            }
            self.settled.push_back(LiveSettled {
                began_at: turn.began_at,
                at,
                says: turn.says,
                failed: true,
                error: Some(format!("Claude Code exited: {why}")),
            });
            if self.settled.len() > SETTLED_KEPT {
                self.settled.pop_front();
            }
            if !self.parked && !self.ending && !self.held.is_empty() {
                let held = std::mem::take(&mut self.held);
                self.start_turn(held).await?;
            }
            self.publish();
        }
        Ok(())
    }

    async fn ask(&mut self, ask: Ask) -> Result<(), String> {
        let id = match &ask {
            Ask::Say { id, .. }
            | Ask::Pick { id, .. }
            | Ask::Stop { id, .. }
            | Ask::Force { id, .. }
            | Ask::Compact { id, .. } => id.clone(),
        };
        if !matches!(ask, Ask::Say { .. })
            && let Some((_, frame)) = self.answers.iter().find(|(kept, _)| *kept == id)
        {
            if let Ok(text) = serde_json::to_string(frame) {
                let _ = self.out.send(text);
            }
            return Ok(());
        }
        if self.ending {
            self.reply(
                &id,
                Err((door::refusal::ENDING, "the copy lets the conversation go".into())),
            );
            return Ok(());
        }
        match ask {
            Ask::Say {
                words,
                idle,
                throw,
                ..
            } => {
                if let Some(first) = throw.as_ref().and_then(|t| self.throws.get(t))
                    && *first != id
                {
                    self.aliases.insert(id.clone(), first.clone());
                }
                let say = self.say(&id).to_owned();
                match self.said.get(&say).copied() {
                    Some(Said::Taken(q, t)) => self.reply(&id, Ok(Self::taken(q, t))),
                    Some(Said::Held(_)) => self.owed.push((id, say)),
                    Some(Said::Dropped) => self.reply(
                        &id,
                        Err((
                            door::refusal::NOT_TAKEN,
                            "the conversation let the words go before they went in".into(),
                        )),
                    ),
                    None if words.is_empty() => self.reply(
                        &id,
                        Err((refusal::REFUSED, "the copy remembers no say of this id".into())),
                    ),
                    None if idle && !self.idle() => self.reply(
                        &id,
                        Err((
                            refusal::HARNESS_BUSY,
                            "Claude Code runs a turn of the conversation".into(),
                        )),
                    ),
                    None => {
                        if let Some(throw) = throw {
                            self.throws.insert(throw, id.clone());
                        }
                        if self.turn.is_none() {
                            match self.start_turn(vec![(id.clone(), words)]).await {
                                Ok(()) => {
                                    if let Some(Said::Taken(q, t)) = self.said.get(&id).copied() {
                                        self.reply(&id, Ok(Self::taken(q, t)));
                                    }
                                }
                                Err(why) => {
                                    self.reply(&id, Err((refusal::START_FAILED, why)));
                                }
                            }
                        } else {
                            let at = now_ms();
                            self.held.push((id.clone(), words));
                            self.said.insert(id.clone(), Said::Held(at));
                            self.reply(
                                &id,
                                Ok(json!(DoorSaid {
                                    queued_at: Some(at),
                                    taken_at: None,
                                })),
                            );
                            self.publish();
                        }
                    }
                }
            }
            Ask::Pick {
                model, thinking, ..
            } => {
                let mut changed = false;
                if let Some(m) = model
                    && self.spec.model.as_deref() != Some(m.as_str())
                {
                    self.spec.model = Some(m);
                    changed = true;
                }
                if let Some(t) = thinking
                    && self.spec.thinking.as_deref() != Some(t.as_str())
                {
                    self.spec.thinking = Some(t);
                    changed = true;
                }
                if changed {
                    if self.turn.is_none() {
                        if let Err(why) = self.respawn_child().await {
                            self.reply(&id, Err((refusal::START_FAILED, why)));
                            return Ok(());
                        }
                    } else {
                        self.child_dirty = true;
                    }
                }
                self.publish();
                self.reply(
                    &id,
                    Ok(json!(Picked {
                        model: self.spec.model.clone(),
                        thinking: self.spec.thinking.clone(),
                    })),
                );
            }
            Ask::Stop { say, .. } => {
                let Some(turn) = &self.turn else {
                    self.reply(
                        &id,
                        Ok(json!(DoorStopped {
                            stopped: false,
                            running: Vec::new(),
                        })),
                    );
                    return Ok(());
                };
                if let Some(say) = &say
                    && !turn.says.iter().any(|b| b == self.say(say))
                {
                    self.reply(
                        &id,
                        Err((
                            refusal::OTHER_TURN,
                            "the running turn is not one that the say began".into(),
                        )),
                    );
                    return Ok(());
                }
                if say.is_none() {
                    self.parked = true;
                }
                let stopped = self.abort_turn().await;
                if !self.parked && !self.ending && !self.held.is_empty() {
                    let held = std::mem::take(&mut self.held);
                    let _ = self.start_turn(held).await;
                } else if !self.ending {
                    let _ = self.respawn_child().await;
                }
                self.reply(
                    &id,
                    Ok(json!(DoorStopped {
                        stopped,
                        running: Vec::new(),
                    })),
                );
            }
            Ask::Force { say, .. } => {
                let say = self.say(&say).to_owned();
                let Some(at) = self.held.iter().position(|(held, _)| *held == say) else {
                    let answer = match self.said.get(&say) {
                        Some(Said::Taken(..)) => Ok(json!(DoorStopped {
                            stopped: false,
                            running: Vec::new(),
                        })),
                        _ => Err((refusal::REFUSED, "no words of that say wait here".into())),
                    };
                    self.reply(&id, answer);
                    return Ok(());
                };
                let forced = self.held.remove(at);
                self.held.insert(0, forced);
                self.parked = false;
                let stopped = self.abort_turn().await;
                let held = std::mem::take(&mut self.held);
                if let Err(why) = self.start_turn(held).await {
                    self.reply(&id, Err((refusal::START_FAILED, why)));
                    return Ok(());
                }
                self.reply(
                    &id,
                    Ok(json!(DoorStopped {
                        stopped,
                        running: Vec::new(),
                    })),
                );
            }
            Ask::Compact { .. } => {
                let answer = match self.turn {
                    Some(_) => Err((
                        refusal::HARNESS_BUSY,
                        "Claude Code runs a turn of the conversation".into(),
                    )),
                    None => Ok(json!(DoorCompacted {
                        from: self.began,
                        forgot: 0,
                    })),
                };
                self.reply(&id, answer);
            }
        }
        Ok(())
    }
}

pub async fn keep(turn: Turn) -> Result<(), String> {
    let url = turn.door.clone().unwrap_or_default();
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read where the turn runs: {e}"))?;
    let mut terms = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupts = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let system = turn.bare_system()?;
    let (session_id, has_transcript, source_id) = match (turn.act, turn.id) {
        (Act::Continue, Some(id)) => (id, true, None),
        (Act::Fork, Some(source)) => (uuid::Uuid::new_v4().to_string(), false, Some(source)),
        (Act::New, _) => (uuid::Uuid::new_v4().to_string(), false, None),
        (Act::Continue | Act::Fork, None) => {
            return Err("a continue or a fork must name its conversation".into());
        }
        (Act::Hand, _) => return Err("a hand over is not a turn".into()),
    };
    let spec = ChildSpec {
        binary: turn.binary,
        cwd: cwd.clone(),
        reads: turn.reads,
        system,
        act: turn.act,
        source_id,
        session_id: session_id.clone(),
        has_transcript,
        model: turn.model,
        thinking: turn.thinking,
    };
    // Boot Claude Code warm immediately so Turn 1 pays zero CLI startup latency.
    let child = ClaudeChild::spawn(&spec)?;
    let began = now_ms();
    let (out, outgoing) = mpsc::unbounded_channel();
    let (state, watched) = watch::channel(LiveState::default());
    let (told, mut heard) = mpsc::unbounded_channel();
    let live_welcomed = Arc::new(AtomicBool::new(false));
    let mut copy = Copy::new(
        spec,
        Some(child),
        began,
        Arc::clone(&live_welcomed),
        out,
        state,
    );
    copy.publish();
    let linked = tokio::spawn(link(
        url,
        Hello {
            session: session_id,
            cwd,
        },
        watched,
        outgoing,
        told,
        Arc::clone(&live_welcomed),
    ));
    let outcome = loop {
        let flush_at = copy.live_flush_at();
        let live_flush = async {
            match flush_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            line = async {
                match copy.child.as_mut() {
                    Some(child) => child.out.next_line().await,
                    None => std::future::pending().await,
                }
            } => match line {
                Ok(Some(line)) => copy.child_line(line).await?,
                Ok(None) | Err(_) => copy.child_eof().await?,
            },
            heard = heard.recv() => match heard {
                Some(Heard::Ask(ask)) => copy.ask(ask).await?,
                Some(Heard::Gone(why)) => break Err(format!("{}: the door closed: {why}", refusal::REFUSED)),
                None => break Err(format!("{}: the door's link ended", refusal::REFUSED)),
            },
            () = live_flush => copy.flush_live(),
            _ = terms.recv() => {
                copy.end().await;
                break Ok(());
            }
            _ = interrupts.recv() => {
                copy.end().await;
                break Ok(());
            }
        }
    };
    drop(copy);
    let _ = tokio::time::timeout(DIAL_WITHIN, linked).await;
    outcome
}

async fn link(
    url: String,
    hello: Hello,
    mut state: watch::Receiver<LiveState>,
    mut outgoing: mpsc::UnboundedReceiver<String>,
    told: mpsc::UnboundedSender<Heard>,
    live_welcomed: Arc<AtomicBool>,
) {
    let mut wait = REDIAL_FIRST;
    loop {
        if let Some(socket) = dial(&url).await {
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

async fn dial(url: &str) -> Option<WebSocketStream<TcpStream>> {
    let authority = url.strip_prefix("ws://")?.split('/').next()?;
    let request = url.into_client_request().ok()?;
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

fn closed(frame: Option<CloseFrame>, welcomed: bool) -> Closed {
    match frame.map(|f| (u16::from(f.code), f.reason.to_string())) {
        Some((4400, why)) => Closed::Never(format!("4400 {why}")),
        Some((4410, why)) => Closed::Never(format!("4410 {why}")),
        Some((4409, _)) => Closed::Later,
        _ => Closed::Dropped { welcomed },
    }
}

async fn talk(
    socket: WebSocketStream<TcpStream>,
    hello: &Hello,
    state: &mut watch::Receiver<LiveState>,
    outgoing: &mut mpsc::UnboundedReceiver<String>,
    told: &mpsc::UnboundedSender<Heard>,
    live_welcomed: &AtomicBool,
) -> Closed {
    let (mut sink, mut source) = socket.split();
    let frame = PluginFrame::Hello {
        door: door::DOOR,
        harness: "claude-code".into(),
        pid: std::process::id(),
        session_id: hello.session.clone(),
        mode: DoorMode::Rpc,
        lead: None,
        state: Some(state.borrow_and_update().clone()),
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
                        ..
                    }) = serde_json::from_str::<RuntimeFrame>(text.as_str())
                    {
                        return Ok((door == door::DOOR, entries.is_some(), live));
                    }
                }
                Some(Ok(Message::Close(frame))) => return Err(closed(frame, false)),
                Some(Ok(_)) => {}
                _ => return Err(Closed::Dropped { welcomed: false }),
            }
        }
    })
    .await;
    let (speaks, entries, live) = match welcome {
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
    let mut watching = speaks;
    if speaks {
        state.mark_changed();
    }
    loop {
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
                    if let Ok(RuntimeFrame::Ask(ask)) = serde_json::from_str::<RuntimeFrame>(text.as_str()) {
                        let _ = told.send(Heard::Ask(ask));
                    }
                }
                Some(Ok(Message::Close(frame))) => return closed(frame, true),
                Some(Ok(_)) => {}
                _ => return Closed::Dropped { welcomed: true },
            },
            changed = state.changed(), if watching => {
                if changed.is_err() {
                    watching = false;
                    continue;
                }
                if let Some(at) = sent_at {
                    tokio::time::sleep_until(at + STATE_EVERY).await;
                }
                while let Ok(text) = outgoing.try_recv() {
                    if speaks && sink.send(Message::text(text)).await.is_err() {
                        return Closed::Dropped { welcomed: true };
                    }
                }
                let frame = PluginFrame::State { state: state.borrow_and_update().clone() };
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

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::door::DoorSayMode;
    use tokio::net::TcpListener;

    /// A kept tool-less Claude Code door launches `claude -p --tools ""` with stream-json,
    /// streams `stream_event` deltas over `PluginFrame::Live` with the real message id,
    /// settles cleanly on `result`, and switches models cleanly via `Ask::Pick`.
    #[tokio::test]
    async fn kept_door_streams_live_deltas_and_switches_models() {
        let dir = crate::registry::tests::Scratch::new("door-live");
        let binary = dir.path().join("claude");
        let log = dir.path().join("args.log");
        crate::tests::stand_in(
            &binary,
            &format!(
                r#"#!/bin/sh
echo "$*" >> '{log}'
while IFS= read -r line; do
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"msg_01live"}}}}}}'
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"{{\"op\":\"shape\"}}"}}}}}}'
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"\n"}}}}}}'
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_delta","delta":{{"stop_reason":"end_turn"}}}}}}'
  printf '%s\n' '{{"type":"result","is_error":false,"subtype":"success"}}'
done
"#,
                log = log.display()
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");
        let bare_file = dir.path().join("bare-system.txt");
        std::fs::write(&bare_file, "Draw JSON strokes only.").unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: PluginFrame = serde_json::from_str(first.as_str()).unwrap();
            assert!(matches!(
                hello,
                PluginFrame::Hello {
                    ref harness,
                    mode: DoorMode::Rpc,
                    ..
                } if harness == "claude-code"
            ));
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();

            let say = RuntimeFrame::Ask(Ask::Say {
                id: "s1".into(),
                words: "draw a box".into(),
                mode: DoorSayMode::Steer,
                idle: false,
                throw: Some("t1".into()),
            });
            ws.send(Message::text(serde_json::to_string(&say).unwrap()))
                .await
                .unwrap();

            let mut live_text = String::new();
            let mut live_message = None;
            let mut live_stopped = None;
            let mut settled = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
                match frame {
                    PluginFrame::Live(live) => {
                        live_message = Some(live.message);
                        for p in live.parts {
                            if p.voice == Voice::Agent {
                                live_text.push_str(&p.text);
                            }
                        }
                        if let Some(end) = live.end {
                            live_stopped = Some(end.stop);
                        }
                    }
                    PluginFrame::State { state } if !state.settled.is_empty() => {
                        settled = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(settled);
            assert_eq!(live_message.as_deref(), Some("msg_01live"));
            assert_eq!(live_text, "{\"op\":\"shape\"}\n");
            assert_eq!(live_stopped, Some(LiveStop::Stop));

            // Pick a new model and verify clean Answer + respawn with --resume.
            let pick = RuntimeFrame::Ask(Ask::Pick {
                id: "p1".into(),
                model: Some("haiku".into()),
                thinking: None,
            });
            ws.send(Message::text(serde_json::to_string(&pick).unwrap()))
                .await
                .unwrap();
            let mut picked_ok = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
                if let PluginFrame::Answer { id, ok, .. } = frame
                    && id == "p1"
                {
                    assert_eq!(ok.unwrap()["model"], "haiku");
                    picked_ok = true;
                    break;
                }
            }
            assert!(picked_ok);
            let close = CloseFrame {
                code: CloseCode::from(4410),
                reason: "done".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
        });

        let turn = Turn {
            binary,
            act: Act::New,
            id: None,
            worktree: false,
            model: Some("sonnet".into()),
            thinking: None,
            reads: Vec::new(),
            bare: None,
            bare_file: Some(bare_file),
            bare_tools: steery_sdk::wire::harness::BareTools::None,
            door: Some(url),
            steery_config: None,
            folder: None,
        };
        let _ = keep(turn).await;
        server.await.unwrap();

        let calls = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = calls.lines().collect();
        assert_eq!(lines.len(), 2, "initial warm spawn + model-switch respawn: {calls}");
        assert!(lines[0].contains("--tools  ") || lines[0].contains("--tools "));
        assert!(lines[0].contains("--session-id"));
        assert!(lines[0].contains("--model sonnet"));
        assert!(lines[1].contains("--resume"));
        assert!(lines[1].contains("--model haiku"));
    }
}
