//! A kept Claude Code turn behind Steery's plugin door (`Stdin::Held`, PROTOCOL.md §4.4):
//! keeps one warm `claude -p --input-format stream-json --output-format stream-json` process
//! alive across turns under `BareTools::None` (`--tools ""`, zero MCP servers, no
//! `CLAUDE.md` or auto-memory), streams `stream_event` text and thinking deltas over
//! `PluginFrame::Live` at 16 ms cadence, persists the Claude Code transcript so `--resume`
//! survives model switches or process restarts, and answers `Ask::Say`, `Ask::Pick`,
//! `Ask::Stop`, `Ask::Force`, and `Ask::Compact`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use steery_driver_common::live::LiveStream;
use steery_driver_common::live_call;
use steery_sdk::refusal;
use steery_sdk::start::{AsyncChild, Command, Stdio};
use steery_sdk::wire::door::{
    self, Ask, DoorCompacted, DoorMode, DoorSaid, DoorSayMode, DoorStopped, LiveStop, PluginFrame,
    RuntimeFrame,
};
use steery_sdk::wire::harness::{
    Act, BareTools, LiveCall, LiveEnded, LiveRetry, LiveSettled, LiveState, LiveTurn, Picked, Voice,
};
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

use crate::turn::{BARE_ENV, BYPASS_FLAG, STEERY, Turn, efforts};

const DIAL_WITHIN: Duration = Duration::from_secs(5);
const INTERRUPT_WITHIN: Duration = Duration::from_millis(1500);
const STATE_EVERY: Duration = Duration::from_millis(15);
const REDIAL_FIRST: Duration = Duration::from_millis(250);
const REDIAL_MOST: Duration = Duration::from_secs(2);
const REDIAL_OLD: Duration = Duration::from_secs(5);
const ANSWERS_KEPT: usize = 256;
const ENDED_KEPT: usize = 64;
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
    /// True once this child process has emitted at least one valid JSON frame on stdout,
    /// proving it accepted its CLI flags and session ID rather than exiting on startup.
    ready: bool,
}

struct ChildSpec {
    binary: PathBuf,
    cwd: PathBuf,
    reads: Vec<PathBuf>,
    system: Option<String>,
    is_bare: bool,
    bare_tools: BareTools,
    worktree: bool,
    steery_config: Option<PathBuf>,
    folder: Option<PathBuf>,
    keyed: bool,
    act: Act,
    source_id: Option<String>,
    session_id: String,
    has_transcript: bool,
    model: Option<String>,
    thinking: Option<String>,
}

impl ChildSpec {
    /// Whether the conversation has begun: a turn of it ended well, or its transcript is on
    /// disk. Claude Code refuses a `--session-id` whose transcript exists, and a child that
    /// died or failed in its first turn leaves one behind.
    fn begun(&self, root: Option<&Path>) -> bool {
        self.has_transcript
            || root
                .and_then(|root| std::fs::read_dir(root.join("projects")).ok())
                .is_some_and(|projects| {
                    let name = format!("{}.jsonl", self.session_id);
                    projects.flatten().any(|project| project.path().join(&name).is_file())
                })
    }

    /// The arguments that name the conversation a child runs.
    fn conversation(&self, begun: bool) -> Vec<&str> {
        match self.source_id.as_deref() {
            _ if begun => vec!["--resume", &self.session_id],
            Some(source) if self.act == Act::Fork => vec![
                "--resume",
                source,
                "--fork-session",
                "--session-id",
                &self.session_id,
            ],
            _ => vec!["--session-id", &self.session_id],
        }
    }
}

impl ClaudeChild {
    fn spawn(spec: &ChildSpec) -> Result<Self, String> {
        let root = std::env::var_os("HOME")
            .map(PathBuf::from)
            .and_then(|home| steery_driver_common::claude::root(&home).ok());
        let begun = spec.begun(root.as_deref());
        let mut command = Command::new(&spec.binary);
        let steery_env: serde_json::Map<String, Value> = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| name.starts_with(STEERY))
            .map(|(name, value)| (name, Value::String(value)))
            .collect();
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
        command.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
        ]);
        let toolless_bare = spec.is_bare && spec.bare_tools == BareTools::None;
        if toolless_bare {
            for (key, value) in BARE_ENV {
                command.env(key, value);
            }
            command.args([
                "--setting-sources",
                "",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--disable-slash-commands",
                "--tools",
                "",
            ]);
        } else {
            command.args([
                BYPASS_FLAG,
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
            ]);
            if spec.worktree && spec.act != Act::Continue && !begun {
                command.arg("-w");
            }
            if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
                && let Ok(root) = steery_driver_common::claude::root(&home)
            {
                let iso_config_dir = crate::turn::prepare_isolated_claude_config_dir(
                    &home,
                    &root,
                    spec.folder.as_deref(),
                )?;
                if std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR")
                    .is_none_or(|value| value.is_empty())
                    && let Some(orig_dir) =
                        std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty())
                {
                    command.env("CLAUDE_SECURESTORAGE_CONFIG_DIR", orig_dir);
                }
                command.env("CLAUDE_CONFIG_DIR", &iso_config_dir);
                if let Some(projected_home) =
                    steery_driver_common::isolation::project_home_without_agents(
                        &home,
                        &iso_config_dir
                            .parent()
                            .unwrap_or(&iso_config_dir)
                            .join("home"),
                    )?
                {
                    command.env("HOME", projected_home);
                }
                let isolated = spec
                    .steery_config
                    .as_deref()
                    .map(crate::setup::launch_dir);
                let steery_hooks = isolated
                    .as_deref()
                    .and_then(crate::turn::load_steery_hooks);
                if spec.is_bare {
                    command.args(["--tools", "Bash", "--mcp-config", r#"{"mcpServers":{}}"#]);
                } else {
                    let iso_env = std::env::var_os(
                        steery_driver_common::mcp::ISOLATED_MCP_CONFIG_ENV,
                    )
                    .map(PathBuf::from);
                    let mcp_arg = crate::turn::isolated_mcp_config(
                        &iso_config_dir,
                        isolated.as_deref(),
                        iso_env.as_deref(),
                        Some(&spec.session_id),
                    )?;
                    command.args(["--mcp-config".to_owned(), mcp_arg]);
                    if let Some(dir) = isolated.as_deref() {
                        let skill = dir.join("SKILL.md");
                        if let Ok(raw) = std::fs::read_to_string(&skill)
                            && let Some(block) = crate::turn::skill_block(&raw)
                        {
                            command.args(["--append-system-prompt".to_owned(), block]);
                        }
                    }
                }
                let mut env = steery_env;
                env.extend(BARE_ENV.map(|(k, v)| (k.to_owned(), Value::from(v))));
                let settings = crate::turn::settings(
                    None,
                    steery_hooks.as_ref(),
                    Some(&env),
                    spec.keyed,
                )?;
                command.args(["--settings".to_owned(), settings]);
            }
        }
        command.args(spec.conversation(begun));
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
            None if toolless_bare => {
                command.args(["--settings", r#"{"alwaysThinkingEnabled":false}"#]);
                command.env("MAX_THINKING_TOKENS", "0");
            }
            None => {}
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
            ready: false,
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

    async fn interrupt(&mut self, request_id: &str) -> Result<(), String> {
        let line = json!({
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": "interrupt",
            }
        });
        self.stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("Claude Code took no interrupt: {e}"))?;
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

struct FormingTool {
    id: String,
    tool: String,
    json_buf: String,
}

struct ActiveTurn {
    began_at: u64,
    says: Vec<String>,
    cancelled: bool,
    interrupt_deadline: Option<Instant>,
    saw_stream_delta: bool,
    stop_reason: Option<String>,
    retry: Option<LiveRetry>,
    forming_blocks: HashMap<usize, FormingTool>,
    live: LiveStream,
}

#[derive(Clone)]
enum Said {
    Held(u64),
    Starting(u64),
    Taken(u64, u64),
    Failed(String),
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
    interrupt_seq: u64,
    began: u64,
    turn: Option<ActiveTurn>,
    held: Vec<(String, String)>,
    said: HashMap<String, Said>,
    throws: HashMap<String, String>,
    aliases: HashMap<String, String>,
    owed: Vec<(String, String)>,
    stops: Vec<(String, Instant)>,
    answers: VecDeque<(String, PluginFrame)>,
    calls: Vec<LiveCall>,
    ended: VecDeque<LiveEnded>,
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
            interrupt_seq: 0,
            began,
            turn: None,
            held: Vec::new(),
            said: HashMap::new(),
            throws: HashMap::new(),
            aliases: HashMap::new(),
            owed: Vec::new(),
            stops: Vec::new(),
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

    fn send_frames(&self, frames: Vec<PluginFrame>) {
        for frame in frames {
            self.send_frame(frame);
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
            calls: self.calls.clone(),
            ended: self.ended.iter().cloned().collect(),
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

    fn confirm_starting(&mut self) {
        if let Some(child) = self.child.as_mut() {
            child.ready = true;
        }
        let at = now_ms();
        let mut confirmed = false;
        if let Some(turn) = self.turn.as_ref() {
            for id in &turn.says {
                if let Some(Said::Starting(queued)) = self.said.get(id) {
                    self.said.insert(id.clone(), Said::Taken(*queued, at));
                    confirmed = true;
                }
            }
        }
        if confirmed {
            for (ask, say) in std::mem::take(&mut self.owed) {
                match self.said.get(&say) {
                    Some(Said::Taken(q, t)) => {
                        let answer = Self::taken(*q, *t);
                        self.reply(&ask, Ok(answer));
                    }
                    _ => self.owed.push((ask, say)),
                }
            }
        }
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
        let child_ready = self.child.as_ref().is_some_and(|child| child.ready);
        self.turn_seq += 1;
        let at = now_ms();
        let ids: Vec<String> = says.into_iter().map(|(id, _)| id).collect();
        for id in &ids {
            let queued = match self.said.get(id) {
                Some(Said::Held(q) | Said::Starting(q)) => *q,
                _ => at,
            };
            let next = if child_ready {
                Said::Taken(queued, at)
            } else {
                Said::Starting(queued)
            };
            self.said.insert(id.clone(), next);
        }
        if child_ready {
            for (ask, say) in std::mem::take(&mut self.owed) {
                match self.said.get(&say) {
                    Some(Said::Taken(q, t)) => {
                        let answer = Self::taken(*q, *t);
                        self.reply(&ask, Ok(answer));
                    }
                    _ => self.owed.push((ask, say)),
                }
            }
        }
        self.turn = Some(ActiveTurn {
            began_at: at,
            says: ids,
            cancelled: false,
            interrupt_deadline: None,
            saw_stream_delta: false,
            stop_reason: None,
            retry: None,
            forming_blocks: HashMap::new(),
            live: LiveStream::new(format!("claude-{}-{}", self.spec.session_id, self.turn_seq)),
        });
        self.parked = false;
        self.publish();
        Ok(())
    }

    fn fail_says(&mut self, ids: &[String], error: &str) {
        for id in ids {
            self.said
                .insert(id.clone(), Said::Failed(error.to_owned()));
        }
        self.throws.retain(|_, say| !ids.contains(say));
        self.aliases.retain(|_, say| !ids.contains(say));
        for (ask, say) in std::mem::take(&mut self.owed) {
            if ids.contains(&say) {
                self.reply(&ask, Err((refusal::START_FAILED, error.to_owned())));
            } else {
                self.owed.push((ask, say));
            }
        }
    }

    async fn start_held(&mut self) -> Result<(), String> {
        let held = std::mem::take(&mut self.held);
        let ids: Vec<String> = held.iter().map(|(id, _)| id.clone()).collect();
        if let Err(why) = self.start_turn(held).await {
            self.fail_says(&ids, &why);
            self.publish();
            return Err(why);
        }
        Ok(())
    }

    fn interrupt_deadline(&self) -> Option<Instant> {
        self.turn
            .as_ref()
            .and_then(|t| t.interrupt_deadline)
            .into_iter()
            .chain(self.stops.iter().map(|(_, at)| *at))
            .min()
    }

    async fn request_interrupt(&mut self) {
        let Some(turn) = self.turn.as_mut() else {
            return;
        };
        if turn.cancelled {
            return;
        }
        turn.cancelled = true;
        turn.interrupt_deadline = Some(Instant::now() + INTERRUPT_WITHIN);
        self.interrupt_seq += 1;
        let req_id = format!("int-{}", self.interrupt_seq);
        let sent = match self.child.as_mut() {
            Some(child) => child.interrupt(&req_id).await,
            None => Err("Claude Code child is not running".into()),
        };
        if sent.is_err() {
            self.escalate_interrupt().await;
        }
    }

    async fn escalate_interrupt(&mut self) {
        let stopped = self.abort_turn().await;
        let answer = json!(DoorStopped {
            stopped,
            running: Vec::new(),
        });
        for (ask, _) in std::mem::take(&mut self.stops) {
            self.reply(&ask, Ok(answer.clone()));
        }
        if !self.parked && !self.ending && !self.held.is_empty() {
            let _ = self.start_held().await;
        } else if !self.ending {
            let _ = self.respawn_child().await;
        }
    }

    async fn abort_turn(&mut self) -> bool {
        let Some(mut turn) = self.turn.take() else {
            return false;
        };
        let was_ready = self.child.as_ref().is_some_and(|child| child.ready);
        if let Some(child) = self.child.take() {
            child.kill().await;
        }
        let mut dropped_starting = false;
        if !was_ready {
            for id in &turn.says {
                if matches!(self.said.get(id), Some(Said::Starting(_))) {
                    self.said.insert(id.clone(), Said::Dropped);
                    dropped_starting = true;
                }
            }
            if dropped_starting {
                let line = "the conversation let the words go before they went in".to_owned();
                for (ask, say) in std::mem::take(&mut self.owed) {
                    match self.said.get(&say) {
                        Some(Said::Dropped) => {
                            self.reply(&ask, Err((door::refusal::NOT_TAKEN, line.clone())));
                        }
                        _ => self.owed.push((ask, say)),
                    }
                }
            }
        }
        let at = now_ms();
        if self.streams_live() {
            self.send_frames(turn.live.finish_all(
                LiveStop::Aborted,
                at,
                std::time::Instant::now(),
            ));
        }
        self.calls.clear();
        if !dropped_starting {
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

    async fn child_line(&mut self, line: String) {
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            return;
        };
        let frame_type = frame.get("type").and_then(Value::as_str);
        // A fresh child whose very first stdout frame is an error `result` rejected the
        // launch (bad model/effort/session/auth) rather than starting a turn; never confirm
        // `Said::Starting` as `Taken` before `finish_result` inspects it.
        let immediate_result_error = frame_type == Some("result")
            && !self.turn.as_ref().is_some_and(|t| t.cancelled)
            && result_error(&frame).is_some();
        if !immediate_result_error {
            self.confirm_starting();
        }
        match frame_type {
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
                    return;
                };
                self.handle_stream_event(event);
            }
            Some("assistant") => {
                if let Some(message) = frame.get("message").filter(|v| v.is_object()) {
                    self.handle_assistant(message);
                }
            }
            Some("user") => {
                if let Some(message) = frame.get("message").filter(|v| v.is_object()) {
                    self.handle_user(message);
                }
            }
            Some("control_response") => {
                if frame
                    .pointer("/response/subtype")
                    .and_then(Value::as_str)
                    == Some("error")
                    && self.turn.as_ref().is_some_and(|t| t.cancelled)
                {
                    self.escalate_interrupt().await;
                }
            }
            Some("result") => {
                self.finish_result(&frame).await;
            }
            _ => {}
        }
    }

    fn handle_stream_event(&mut self, event: &Value) {
        let now = now_ms();
        let instant = std::time::Instant::now();
        let streams = self.streams_live();
        match event.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(id) = event.pointer("/message/id").and_then(Value::as_str) {
                    let ended = if let Some(turn) = self.turn.as_mut() {
                        if turn.live.has_activity() && turn.live.message() != id {
                            let stop = match turn.stop_reason.as_deref() {
                                Some("tool_use") => LiveStop::ToolUse,
                                Some("max_tokens") => LiveStop::Length,
                                _ => LiveStop::Stop,
                            };
                            let out = if streams {
                                turn.live.finish_all(stop, now, instant)
                            } else {
                                Vec::new()
                            };
                            turn.live = LiveStream::new(id);
                            turn.saw_stream_delta = false;
                            turn.stop_reason = None;
                            turn.forming_blocks.clear();
                            out
                        } else {
                            turn.live.set_message(id);
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    };
                    self.send_frames(ended);
                }
            }
            Some("content_block_start") => {
                let Some(block) = event.get("content_block") else {
                    return;
                };
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(turn) = self.turn.as_mut() {
                            turn.live.separate(Voice::Agent, "\n");
                        }
                    }
                    Some("thinking") => {
                        if let Some(turn) = self.turn.as_mut() {
                            turn.live.separate(Voice::Thought, "\n");
                        }
                    }
                    Some("tool_use") => {
                        let index = event
                            .get("index")
                            .and_then(Value::as_u64)
                            .and_then(|n| usize::try_from(n).ok())
                            .unwrap_or(0);
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let tool = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned();
                        let frame = self.turn.as_mut().and_then(|turn| {
                            turn.forming_blocks.insert(
                                index,
                                FormingTool {
                                    id: id.clone(),
                                    tool: tool.clone(),
                                    json_buf: String::new(),
                                },
                            );
                            streams
                                .then(|| turn.live.set_forming(Some(tool.clone()), now, instant))
                                .flatten()
                        });
                        if let Some(frame) = frame {
                            self.send_frame(frame);
                        }
                        if !id.is_empty() && !self.calls.iter().any(|c| c.id == id) {
                            let (group, server) = live_call::classify_tool(&tool);
                            self.calls.push(LiveCall {
                                id,
                                tool,
                                since: now,
                                group,
                                server,
                                detail: None,
                                about: None,
                                output: None,
                                output_at: None,
                                children: Vec::new(),
                                jobs: Vec::new(),
                            });
                            self.publish();
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let Some(delta) = event.get("delta") else {
                    return;
                };
                if delta.get("type").and_then(Value::as_str) == Some("input_json_delta") {
                    if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                        && let Some(index) = event
                            .get("index")
                            .and_then(Value::as_u64)
                            .and_then(|n| usize::try_from(n).ok())
                        && let Some(turn) = self.turn.as_mut()
                        && let Some(forming) = turn.forming_blocks.get_mut(&index)
                        && forming.json_buf.len() < 16_384
                    {
                        forming.json_buf.push_str(partial);
                    }
                    return;
                }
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
                    turn.live.push(voice, text, now, instant)
                });
                if streams
                    && let Some(frame) = frame
                {
                    self.send_frame(frame);
                }
            }
            Some("content_block_stop") => {
                let Some(index) = event
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                else {
                    return;
                };
                let finished = self
                    .turn
                    .as_mut()
                    .and_then(|turn| turn.forming_blocks.remove(&index));
                if let Some(forming) = finished {
                    let frame = self.turn.as_mut().and_then(|turn| {
                        streams
                            .then(|| turn.live.set_forming(None, now, instant))
                            .flatten()
                    });
                    if let Some(frame) = frame {
                        self.send_frame(frame);
                    }
                    let input: Value =
                        serde_json::from_str(&forming.json_buf).unwrap_or(Value::Null);
                    self.upsert_tool_call(&forming.id, &forming.tool, &input, now);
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

    fn upsert_tool_call(&mut self, id: &str, tool: &str, input: &Value, since: u64) {
        if id.is_empty() {
            return;
        }
        let parsed = crate::calls::call(id, tool, input.clone());
        let detail = live_call::extract_detail(&parsed.tool, &parsed.input);
        let about = live_call::extract_about(
            &parsed.tool,
            &parsed.input,
            None,
            detail.as_deref(),
        );
        if let Some(existing) = self.calls.iter_mut().find(|c| c.id == id) {
            let mut changed = false;
            if existing.tool != parsed.tool {
                existing.tool = parsed.tool;
                changed = true;
            }
            if existing.group != Some(parsed.group) {
                existing.group = Some(parsed.group);
                changed = true;
            }
            if parsed.server.is_some() && existing.server != parsed.server {
                existing.server = parsed.server;
                changed = true;
            }
            if detail.is_some() && existing.detail != detail {
                existing.detail = detail;
                changed = true;
            }
            if about.is_some() && existing.about != about {
                existing.about = about;
                changed = true;
            }
            if changed {
                self.publish();
            }
        } else {
            self.calls.push(LiveCall {
                id: id.to_owned(),
                tool: parsed.tool,
                since,
                group: Some(parsed.group),
                server: parsed.server,
                detail,
                about,
                output: None,
                output_at: None,
                children: Vec::new(),
                jobs: Vec::new(),
            });
            self.publish();
        }
    }

    fn handle_user(&mut self, message: &Value) {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            return;
        };
        let now = now_ms();
        let mut changed = false;
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(pos) = self.calls.iter().position(|c| c.id == id) {
                self.calls.remove(pos);
                self.ended.push_back(LiveEnded {
                    id: id.to_owned(),
                    at: now,
                });
                if self.ended.len() > ENDED_KEPT {
                    self.ended.pop_front();
                }
                changed = true;
            }
        }
        if changed {
            self.publish();
        }
    }

    fn handle_assistant(&mut self, message: &Value) {
        let now = now_ms();
        let mut tool_calls = Vec::new();
        if let Some(parts) = message.get("content").and_then(Value::as_array) {
            for part in parts {
                if part.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let (Some(id), Some(name)) = (
                        part.get("id").and_then(Value::as_str),
                        part.get("name").and_then(Value::as_str),
                    )
                {
                    tool_calls.push((
                        id.to_owned(),
                        name.to_owned(),
                        part.get("input").cloned().unwrap_or(Value::Null),
                    ));
                }
            }
        }
        for (id, name, input) in tool_calls {
            self.upsert_tool_call(&id, &name, &input, now);
        }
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
            if !text.is_empty() {
                turn.live.separate(voice, "\n");
                if let Some(frame) =
                    turn.live.push(voice, text, now, std::time::Instant::now())
                {
                    frames.push(frame);
                }
            }
        }
        if self.streams_live() {
            for frame in frames {
                self.send_frame(frame);
            }
        }
    }

    async fn finish_result(&mut self, frame: &Value) {
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        let was_ready = self.child.as_ref().is_some_and(|child| child.ready);
        // Real Claude Code 2.1.x emits `subtype: "error_during_execution"` (sometimes with
        // `is_error: true`) when cleanly interrupted via `control_request: interrupt` during a
        // warm steer or stop. An intentionally cancelled turn must always settle as `Aborted`
        // (`failed: false`, `error: None`) rather than flashing a spurious execution failure.
        let error = (!turn.cancelled).then(|| result_error(frame)).flatten();
        let is_error = error.is_some();
        let mut failed_starts: Vec<String> = Vec::new();
        if !was_ready && is_error {
            for id in &turn.says {
                if matches!(self.said.get(id), Some(Said::Starting(_))) {
                    failed_starts.push(id.clone());
                }
            }
        }
        if !failed_starts.is_empty() {
            let reason = error.as_deref().unwrap_or("the turn failed");
            self.fail_says(&failed_starts, reason);
            self.calls.clear();
        } else {
            let stop = if turn.cancelled {
                LiveStop::Aborted
            } else if is_error {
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
            if self.streams_live() {
                self.send_frames(turn.live.finish_all(
                    stop,
                    at,
                    std::time::Instant::now(),
                ));
            }
            self.calls.clear();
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
        }
        let stopped_reply = json!(DoorStopped {
            stopped: true,
            running: Vec::new(),
        });
        for (ask, _) in std::mem::take(&mut self.stops) {
            self.reply(&ask, Ok(stopped_reply.clone()));
        }
        if self.child_dirty && !self.ending {
            let _ = self.respawn_child().await;
        }
        if self.parked || self.ending {
            self.drop_held();
        } else if !self.held.is_empty() {
            let _ = self.start_held().await;
        }
        self.publish();
    }

    async fn child_eof(&mut self) {
        let (was_ready, why) = match self.child.take() {
            Some(child) => (child.ready, child.exit_words().await),
            None => (true, "Claude Code closed its output".into()),
        };
        if let Some(mut turn) = self.turn.take() {
            let error = format!("Claude Code exited: {why}");
            let mut failed_starts: Vec<String> = Vec::new();
            if !was_ready {
                for id in &turn.says {
                    if matches!(self.said.get(id), Some(Said::Starting(_))) {
                        failed_starts.push(id.clone());
                    }
                }
            }
            if !failed_starts.is_empty() {
                self.fail_says(&failed_starts, &error);
                self.calls.clear();
            } else {
                let at = now_ms();
                if self.streams_live() {
                    self.send_frames(turn.live.finish_all(
                        LiveStop::Error,
                        at,
                        std::time::Instant::now(),
                    ));
                }
                self.calls.clear();
                self.settled.push_back(LiveSettled {
                    began_at: turn.began_at,
                    at,
                    says: turn.says,
                    failed: true,
                    error: Some(error),
                });
                if self.settled.len() > SETTLED_KEPT {
                    self.settled.pop_front();
                }
            }
            let stopped_reply = json!(DoorStopped {
                stopped: true,
                running: Vec::new(),
            });
            for (ask, _) in std::mem::take(&mut self.stops) {
                self.reply(&ask, Ok(stopped_reply.clone()));
            }
            if !self.parked && !self.ending && !self.held.is_empty() {
                let _ = self.start_held().await;
            }
            self.publish();
        }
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
                mode,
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
                match self.said.get(&say).cloned() {
                    Some(Said::Taken(q, t)) => self.reply(&id, Ok(Self::taken(q, t))),
                    Some(Said::Held(_) | Said::Starting(_)) => self.owed.push((id, say)),
                    Some(Said::Failed(why)) if words.is_empty() => {
                        self.reply(&id, Err((refusal::START_FAILED, why)));
                    }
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
                    None | Some(Said::Failed(_)) if idle && !self.idle() => self.reply(
                        &id,
                        Err((
                            refusal::HARNESS_BUSY,
                            "Claude Code runs a turn of the conversation".into(),
                        )),
                    ),
                    None | Some(Said::Failed(_)) => {
                        if let Some(throw) = throw {
                            self.throws.insert(throw, id.clone());
                        }
                        if self.turn.is_none() {
                            match self.start_turn(vec![(id.clone(), words)]).await {
                                Ok(()) => match self.said.get(&id) {
                                    Some(Said::Taken(q, t)) => {
                                        self.reply(&id, Ok(Self::taken(*q, *t)));
                                    }
                                    Some(Said::Starting(_)) => {
                                        self.owed.push((id.clone(), id));
                                    }
                                    _ => {}
                                },
                                Err(why) => {
                                    self.fail_says(std::slice::from_ref(&id), &why);
                                    self.reply(&id, Err((refusal::START_FAILED, why)));
                                }
                            }
                        } else if mode == DoorSayMode::Steer {
                            // Force-steer immediately over stream-json `interrupt` on the warm
                            // process (falling back to kill+respawn only past INTERRUPT_WITHIN).
                            let at = now_ms();
                            self.held.push((id.clone(), words));
                            self.said.insert(id.clone(), Said::Held(at));
                            self.owed.push((id.clone(), id.clone()));
                            self.parked = false;
                            self.request_interrupt().await;
                            self.publish();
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
                if let Some(picked) = model.as_deref()
                    && let Some(root) = std::env::var_os("HOME")
                        .map(PathBuf::from)
                        .and_then(|home| steery_driver_common::claude::root(&home).ok())
                    && let Err(why) = crate::drive::validate_model(&root, Some(picked))
                {
                    self.reply(&id, Err((refusal::MODEL_MISSING, why)));
                    return Ok(());
                }
                let same_model = match (model.as_deref(), self.spec.model.as_deref()) {
                    (None, _) => true,
                    (Some(picked), Some(prev)) => {
                        steery_sdk::model_match::same_model_liberal(picked, prev)
                    }
                    (Some(_), None) => false,
                };
                let mut changed = false;
                if let Some(m) = model
                    && self.spec.model.as_deref() != Some(m.as_str())
                {
                    self.spec.model = Some(m);
                    changed = true;
                }
                if let Some(t) = thinking {
                    if self.spec.thinking.as_deref() != Some(t.as_str()) {
                        self.spec.thinking = Some(t);
                        changed = true;
                    }
                } else if (!same_model
                    || self.spec.thinking.as_deref().is_some_and(|level| {
                        self.spec
                            .model
                            .as_deref()
                            .is_some_and(|m| !efforts(m).contains(&level))
                    }))
                    && self.spec.thinking.is_some()
                {
                    self.spec.thinking = None;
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
                self.stops.push((id, Instant::now() + INTERRUPT_WITHIN));
                self.request_interrupt().await;
            }
            Ask::Force { say, .. } => {
                let say = self.say(&say).to_owned();
                let Some(at) = self.held.iter().position(|(held, _)| *held == say) else {
                    let answer = match self.said.get(&say) {
                        Some(Said::Taken(..) | Said::Starting(..)) => Ok(json!(DoorStopped {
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
                if self.turn.is_none() {
                    if let Err(why) = self.start_held().await {
                        self.reply(&id, Err((refusal::START_FAILED, why)));
                        return Ok(());
                    }
                    self.reply(
                        &id,
                        Ok(json!(DoorStopped {
                            stopped: false,
                            running: Vec::new(),
                        })),
                    );
                } else {
                    self.stops.push((id, Instant::now() + INTERRUPT_WITHIN));
                    self.request_interrupt().await;
                }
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

fn result_error(frame: &Value) -> Option<String> {
    let is_error = frame.get("is_error").and_then(Value::as_bool) == Some(true)
        || frame
            .get("subtype")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("error"));
    is_error.then(|| {
        let errors = frame
            .get("errors")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .filter(|s| !s.is_empty());
        errors.unwrap_or_else(|| {
            [
                frame.get("result").and_then(Value::as_str),
                frame.get("subtype").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or("the turn failed")
            .to_owned()
        })
    })
}

pub async fn keep(turn: Turn) -> Result<(), String> {
    let url = turn.door.clone().unwrap_or_default();
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read where the turn runs: {e}"))?;
    let mut terms = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupts = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let system = turn.bare_system()?;
    let is_bare = system.is_some();
    let key = std::env::var_os(steery_driver_common::anthropic::VARIABLE)
        .is_some_and(|key| !key.is_empty());
    let gateway = steery_driver_common::claude::gateway_used();
    let marker = std::env::var_os(crate::sign_in::KEY_MARKER).is_some_and(|m| !m.is_empty());
    let signed = match key && !gateway && !marker {
        true => crate::drive::signed_in(false).await,
        false => None,
    };
    let keyed = crate::turn::through_helper(key, gateway, marker, signed);
    let (session_id, has_transcript, source_id) = match (turn.act, turn.id) {
        (Act::Continue, Some(id)) => (id, true, None),
        (Act::Fork, Some(source)) => (uuid::Uuid::new_v4().to_string(), false, Some(source)),
        (Act::New, _) => (uuid::Uuid::new_v4().to_string(), false, None),
        (Act::Continue | Act::Fork, None) => {
            return Err("a continue or a fork must name its conversation".into());
        }
        (Act::Hand, _) => return Err("a hand over is not a turn".into()),
    };
    // Belt-and-suspenders recovery for `Act::Continue` and `Act::Fork`: if the caller
    // omitted `--model` or `--thinking`, seed from the source transcript's last observed
    // values so `claude --resume` in Steery's isolated `CLAUDE_CONFIG_DIR` never silently
    // reverts effort to `medium`.
    let source_for_recovery = match turn.act {
        Act::Continue => Some(session_id.as_str()),
        Act::Fork => source_id.as_deref(),
        _ => None,
    };
    let active_root = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|home| steery_driver_common::claude::root(&home).ok());
    let (model, thinking) = crate::turn::recover_selection(
        turn.act,
        source_for_recovery,
        turn.model,
        turn.thinking,
        active_root.as_deref(),
    );
    if let Some(root) = active_root.as_deref() {
        crate::drive::validate_model(root, model.as_deref())?;
    }
    let steery_config = turn.steery_config.clone();
    let spec = ChildSpec {
        binary: turn.binary,
        cwd: cwd.clone(),
        reads: turn.reads,
        system,
        is_bare,
        bare_tools: turn.bare_tools,
        worktree: turn.worktree,
        steery_config: turn.steery_config,
        folder: turn.folder,
        keyed,
        act: turn.act,
        source_id,
        session_id: session_id.clone(),
        has_transcript,
        model,
        thinking,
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
        steery_config,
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
        let interrupt_at = copy.interrupt_deadline();
        let interrupt_timeout = async {
            match interrupt_at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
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
                Ok(Some(line)) => copy.child_line(line).await,
                Ok(None) | Err(_) => copy.child_eof().await,
            },
            heard = heard.recv() => match heard {
                Some(Heard::Ask(ask)) => copy.ask(ask).await?,
                Some(Heard::Gone(why)) => break Err(format!("{}: the door closed: {why}", refusal::REFUSED)),
                None => break Err(format!("{}: the door's link ended", refusal::REFUSED)),
            },
            () = interrupt_timeout => copy.escalate_interrupt().await,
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

async fn dial(url: &str, steery_config: Option<&Path>) -> Option<WebSocketStream<TcpStream>> {
    let authority = url.strip_prefix("ws://")?.split('/').next()?;
    let mut request = url.into_client_request().ok()?;
    if !url.contains("/t/")
        && let Some(bearer) = steery_driver_common::door::bearer_header(steery_config)
        && let Ok(value) = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&bearer)
    {
        request
            .headers_mut()
            .insert(tokio_tungstenite::tungstenite::http::header::AUTHORIZATION, value);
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
    let mut hello_state = state.borrow_and_update().clone();
    hello_state.strip_call_details();
    let frame = PluginFrame::Hello {
        door: door::DOOR,
        harness: "claude-code".into(),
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
                    if let Ok(RuntimeFrame::Ask(ask)) = serde_json::from_str::<RuntimeFrame>(text.as_str()) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::door::DoorSayMode;
    use tokio::net::TcpListener;

    /// A fork whose first turn left a transcript goes on in it: a second launch of the same
    /// fork is one Claude Code refuses for good ("Session ID … is already in use").
    #[test]
    fn a_begun_fork_resumes_its_own_conversation() {
        let dir = crate::registry::tests::Scratch::new("door-begun-fork");
        let spec = ChildSpec {
            binary: PathBuf::from("claude"),
            cwd: dir.path().to_path_buf(),
            reads: Vec::new(),
            system: None,
            is_bare: false,
            bare_tools: BareTools::None,
            worktree: false,
            steery_config: None,
            folder: None,
            keyed: false,
            act: Act::Fork,
            source_id: Some("source".into()),
            session_id: "copy".into(),
            has_transcript: false,
            model: None,
            thinking: None,
        };
        let project = dir.path().join("projects/-tmp-work");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("source.jsonl"), "{}\n").unwrap();
        assert_eq!(
            spec.conversation(spec.begun(Some(dir.path()))),
            ["--resume", "source", "--fork-session", "--session-id", "copy"]
        );
        std::fs::write(project.join("copy.jsonl"), "{}\n").unwrap();
        assert_eq!(
            spec.conversation(spec.begun(Some(dir.path()))),
            ["--resume", "copy"]
        );
    }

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

        let server_log = log.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("timed out waiting for door")
                .unwrap();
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
                call_details: true,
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
            // Give the respawned stand-in shell script time to flush its argv line before SIGKILL.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while tokio::time::Instant::now() < deadline {
                let count = std::fs::read_to_string(&server_log)
                    .map(|s| s.lines().count())
                    .unwrap_or(0);
                if count >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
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

    /// A kept full coding turn streams thinking deltas, emits `Live.forming` while tool_use
    /// JSON streams in, populates Protocol 28 `LiveCall` (`group`, `detail`, `about`), rotates
    /// live messages on `tool_use`, and moves completed calls into `LiveState.ended`.
    #[tokio::test]
    async fn kept_door_streams_thinking_and_rich_tool_calls() {
        let dir = crate::registry::tests::Scratch::new("door-coding-live");
        let binary = dir.path().join("claude");
        crate::tests::stand_in(
            &binary,
            r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_01code"}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Inspecting door.rs"}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_stop","index":0}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"cargo test -p acp-family\",\"description\":\"Run ACP tests\"}"}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_stop","index":1}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"tool_use"}}}'
  sleep 0.08
  printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok","is_error":false}]}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"msg_02code"}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"All tests passed."}}}'
  printf '%s\n' '{"type":"stream_event","event":{"type":"message_delta","delta":{"stop_reason":"end_turn"}}}'
  printf '%s\n' '{"type":"result","is_error":false,"subtype":"success"}'
done
"#,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .expect("timed out waiting for door")
                .unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
                call_details: true,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();
            let say = RuntimeFrame::Ask(Ask::Say {
                id: "s1".into(),
                words: "run tests".into(),
                mode: DoorSayMode::Steer,
                idle: false,
                throw: Some("t1".into()),
            });
            ws.send(Message::text(serde_json::to_string(&say).unwrap()))
                .await
                .unwrap();

            let mut thought = String::new();
            let mut agent = String::new();
            let mut saw_forming = None;
            let mut saw_rich_call = None;
            let mut saw_tool_stop = false;
            let mut saw_ended = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(text.as_str()).unwrap() {
                    PluginFrame::Live(live) => {
                        if let Some(f) = live.forming {
                            saw_forming = Some(f);
                        }
                        for p in live.parts {
                            match p.voice {
                                Voice::Thought => thought.push_str(&p.text),
                                Voice::Agent => agent.push_str(&p.text),
                                _ => {}
                            }
                        }
                        if live.end.as_ref().is_some_and(|e| e.stop == LiveStop::ToolUse) {
                            saw_tool_stop = true;
                        }
                    }
                    PluginFrame::State { state } => {
                        if let Some(c) = state.calls.iter().find(|c| c.id == "toolu_1" && c.detail.is_some()) {
                            saw_rich_call = Some(c.clone());
                        }
                        if state.ended.iter().any(|e| e.id == "toolu_1") {
                            saw_ended = true;
                        }
                        if !state.settled.is_empty() {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(thought, "Inspecting door.rs");
            assert_eq!(agent, "All tests passed.");
            assert_eq!(saw_forming.as_deref(), Some("Bash"));
            assert!(saw_tool_stop, "expected LiveStop::ToolUse rotation");
            let call = saw_rich_call.expect("expected rich LiveCall");
            assert_eq!(call.group, Some(steery_sdk::wire::harness::Group::Shell));
            assert_eq!(call.detail.as_deref(), Some("cargo test -p acp-family"));
            assert_eq!(call.about.as_deref(), Some("Run ACP tests"));
            assert!(saw_ended, "expected toolu_1 in LiveState.ended");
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
            bare_file: None,
            bare_tools: steery_sdk::wire::harness::BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep(turn).await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn kept_door_force_steers_immediately_via_stream_json_interrupt() {
        let dir = crate::registry::tests::Scratch::new("door-fast-steer");
        let binary = dir.path().join("claude");
        let log = dir.path().join("spawns.log");
        crate::tests::stand_in(
            &binary,
            &format!(
                r#"#!/usr/bin/env python3
import json, sys

with open({log:?}, "a") as f:
    f.write("spawn\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active = False
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    t = msg.get("type")
    if t == "user":
        text = msg["message"]["content"]
        if text == "long tool":
            active = True
            send({{"type": "stream_event", "event": {{"type": "content_block_start", "index": 0, "content_block": {{"type": "tool_use", "id": "t1", "name": "Bash", "input": {{}}}}}}}})
        else:
            active = False
            send({{"type": "stream_event", "event": {{"type": "content_block_delta", "index": 0, "delta": {{"type": "text_delta", "text": "steered:" + text}}}}}})
            send({{"type": "result", "subtype": "success", "is_error": False, "result": "ok"}})
    elif t == "control_request" and msg.get("request", {{}}).get("subtype") == "interrupt":
        rid = msg["request_id"]
        send({{"type": "control_response", "response": {{"subtype": "success", "request_id": rid, "response": {{"still_queued": []}}}}}})
        if active:
            active = False
            send({{"type": "result", "subtype": "success", "is_error": False, "result": ""}})
"#,
                log = log.display().to_string(),
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
                call_details: true,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();

            // 1. Start a long running tool call.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s1".into(),
                    words: "long tool".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "s1"
                {
                    assert!(ok.unwrap().get("taken_at").is_some());
                    break;
                }
            }

            // 2. Send an immediate steer mid-tool: must interrupt via control_request on the
            // same warm process and return taken_at in milliseconds.
            let t0 = std::time::Instant::now();
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s2".into(),
                    words: "pivot now".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            let mut s2_taken = false;
            let mut saw_steered_text = false;
            let mut settled_count = 0usize;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(&text).unwrap() {
                    PluginFrame::Answer { id, ok, refused, .. } if id == "s2" => {
                        assert_eq!(refused, None);
                        assert!(
                            ok.unwrap().get("taken_at").is_some(),
                            "immediate steer must resolve with taken_at"
                        );
                        assert!(
                            t0.elapsed() < Duration::from_millis(500),
                            "immediate steer took too long: {:?}",
                            t0.elapsed()
                        );
                        s2_taken = true;
                    }
                    PluginFrame::Live(live) => {
                        if live.parts.iter().any(|p| p.text.contains("steered:pivot now")) {
                            saw_steered_text = true;
                        }
                    }
                    PluginFrame::State { state } => {
                        settled_count = state.settled.len();
                        if s2_taken && saw_steered_text && settled_count >= 2 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert!(s2_taken && saw_steered_text && settled_count >= 2);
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
            bare_file: None,
            bare_tools: steery_sdk::wire::harness::BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep(turn).await;
        server.await.unwrap();

        let spawns = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            spawns.lines().count(),
            1,
            "warm stream-json interrupt must NOT SIGKILL/respawn claude: {spawns}"
        );
    }

    #[tokio::test]
    async fn kept_door_interrupt_with_error_during_execution_settles_aborted_not_failed() {
        let dir = crate::registry::tests::Scratch::new("door-interrupt-error-during-execution");
        let binary = dir.path().join("claude");
        crate::tests::stand_in(
            &binary,
            r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active = False
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    t = msg.get("type")
    if t == "user":
        text = msg["message"]["content"]
        if text == "long tool":
            active = True
            send({"type": "stream_event", "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}}})
        elif text == "real fail":
            active = False
            send({"type": "result", "subtype": "error_during_execution", "is_error": True, "errors": ["upstream API returned 500"]})
        else:
            active = False
            send({"type": "stream_event", "event": {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "steered:" + text}}})
            send({"type": "result", "subtype": "success", "is_error": False, "result": "ok"})
    elif t == "control_request" and msg.get("request", {}).get("subtype") == "interrupt":
        rid = msg["request_id"]
        send({"type": "control_response", "response": {"subtype": "success", "request_id": rid, "response": {"still_queued": []}}})
        if active:
            active = False
            # Real Claude Code 2.1.x emits `subtype: "error_during_execution"` when interrupted.
            send({"type": "result", "subtype": "error_during_execution", "is_error": True, "errors": []})
"#,
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await.unwrap().unwrap();
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
                call_details: true,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();

            // 1. Start a long running tool call.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s1".into(),
                    words: "long tool".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "s1"
                {
                    assert!(ok.unwrap().get("taken_at").is_some());
                    break;
                }
            }

            // 2. Steer immediately: Claude Code responds to interrupt with `error_during_execution`.
            // Turn 1 MUST settle with `failed: false, error: None` (never a failure pill).
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s2".into(),
                    words: "ship the link".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            let mut settled = Vec::new();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::State { state } = serde_json::from_str(&text).unwrap() {
                    settled = state.settled;
                    if settled.len() >= 2 {
                        break;
                    }
                }
            }
            assert_eq!(settled.len(), 2);
            assert!(
                !settled[0].failed && settled[0].error.is_none(),
                "interrupted turn with error_during_execution must NOT fail: {:?}",
                settled[0]
            );
            assert!(
                !settled[1].failed && settled[1].error.is_none(),
                "steered turn must succeed: {:?}",
                settled[1]
            );

            // 3. A genuine non-cancelled `error_during_execution` MUST still fail and surface `errors`.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s3".into(),
                    words: "real fail".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::State { state } = serde_json::from_str(&text).unwrap() {
                    if state.settled.len() >= 3 {
                        settled = state.settled;
                        break;
                    }
                }
            }
            assert!(settled[2].failed, "genuine error_during_execution must fail");
            assert_eq!(
                settled[2].error.as_deref(),
                Some("upstream API returned 500"),
                "must surface detailed message from `errors` array"
            );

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
            bare_file: None,
            bare_tools: steery_sdk::wire::harness::BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep(turn).await;
        server.await.unwrap();
    }

    #[test]
    fn continue_recovers_missing_model_and_effort_from_transcript() {
        let dir = crate::registry::tests::Scratch::new("door-recover-effort");
        let root = dir.path().join(".claude");
        let proj = root.join("projects").join("-tmp-work");
        std::fs::create_dir_all(&proj).unwrap();
        let sid = "01a2a827-0e2d-73d3-93d2-0482826ef20b";
        let transcript = proj.join(format!("{sid}.jsonl"));
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","timestamp":"2026-12-24T14:05:16.000Z","message":{"role":"user","content":"start"}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-12-24T14:05:18.000Z","message":{"id":"m1","role":"assistant","model":"claude-opus-5-5","content":[{"type":"thinking","thinking":"deep"},{"type":"text","text":"ok"}]},"effort":"max"}"#,
                "\n"
            ),
        )
        .unwrap();

        // Missing both model and thinking on Continue -> recovered from transcript.
        let (model, thinking) =
            crate::turn::recover_selection(Act::Continue, Some(sid), None, None, Some(&root));
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(thinking.as_deref(), Some("max"));

        // Explicit new thinking is never overwritten.
        let (model, thinking) = crate::turn::recover_selection(
            Act::Continue,
            Some(sid),
            Some("claude-opus-5-5".into()),
            Some("high".into()),
            Some(&root),
        );
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(thinking.as_deref(), Some("high"));

        // Switching to a different model does not blindly carry old model's effort.
        let (model, thinking) = crate::turn::recover_selection(
            Act::Continue,
            Some(sid),
            Some("claude-haiku-4-5".into()),
            None,
            Some(&root),
        );
        assert_eq!(model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(thinking, None);

        // Act::Fork also recovers from source transcript when omitted.
        let (model, thinking) =
            crate::turn::recover_selection(Act::Fork, Some(sid), None, None, Some(&root));
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(thinking.as_deref(), Some("max"));

        // Non-marker sdk-cli transcript is recovered via transcript_for_receipt, and
        // efforts(m) filters out levels unsupported by the model (xhigh on 4.6).
        let sdk_sid = "01a2a827-0e2d-73d3-93d2-0482826ef20c";
        std::fs::write(
            proj.join(format!("{sdk_sid}.jsonl")),
            concat!(
                r#"{"type":"user","entrypoint":"sdk-cli","timestamp":"2026-12-24T14:05:16.000Z","message":{"role":"user","content":"start"}}"#,
                "\n",
                r#"{"type":"assistant","entrypoint":"sdk-cli","timestamp":"2026-12-24T14:05:18.000Z","message":{"id":"m1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"ok"}]},"effort":"xhigh"}"#,
                "\n"
            ),
        )
        .unwrap();
        let (model, thinking) =
            crate::turn::recover_selection(Act::Continue, Some(sdk_sid), None, None, Some(&root));
        assert_eq!(model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(thinking, None, "xhigh is unsupported on claude-opus-4-6");

        let sdk_sid2 = "01a2a827-0e2d-73d3-93d2-0482826ef20d";
        std::fs::write(
            proj.join(format!("{sdk_sid2}.jsonl")),
            concat!(
                r#"{"type":"user","entrypoint":"sdk-cli","timestamp":"2026-12-24T14:05:16.000Z","message":{"role":"user","content":"start"}}"#,
                "\n",
                r#"{"type":"assistant","entrypoint":"sdk-cli","timestamp":"2026-12-24T14:05:18.000Z","message":{"id":"m1","role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"ok"}]},"effort":"high"}"#,
                "\n"
            ),
        )
        .unwrap();
        let (model, thinking) =
            crate::turn::recover_selection(Act::Continue, Some(sdk_sid2), None, None, Some(&root));
        assert_eq!(model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(thinking.as_deref(), Some("high"));

        // Act::New does not read transcript.
        let (model, thinking) =
            crate::turn::recover_selection(Act::New, Some(sid), None, None, Some(&root));
        assert_eq!((model, thinking), (None, None));
    }

    /// When a freshly spawned Claude Code child exits on startup before emitting any stdout
    /// frame (for example `Error: Session ID ... is already in use`), the door must refuse
    /// `Ask::Say` with `start-failed` instead of falsely confirming `Taken` / delivered.
    /// A subsequent `Ask::Say` once the child boots cleanly confirms `Taken` and settles.
    #[tokio::test]
    async fn startup_exit_refuses_say_with_start_failed_instead_of_taken() {
        let dir = crate::registry::tests::Scratch::new("door-startup-exit");
        let binary = dir.path().join("claude");
        let marker = dir.path().join("failed-once");
        crate::tests::stand_in(
            &binary,
            &format!(
                r#"#!/bin/sh
if [ ! -f {marker:?} ]; then
  touch {marker:?}
  IFS= read -r _
  echo 'Error: Session ID 0baac31b-662b-47e7-beff-0b6a142405a4 is already in use.' >&2
  exit 1
fi
while IFS= read -r line; do
  printf '%s\n' '{{"type":"system","subtype":"init","session_id":"recovered"}}'
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"msg_ok"}}}}}}'
  printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"ok"}}}}}}'
  printf '%s\n' '{{"type":"result","is_error":false,"subtype":"success"}}'
done
"#
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _hello = ws.next().await.unwrap().unwrap();
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
                call_details: true,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();

            let first = RuntimeFrame::Ask(Ask::Say {
                id: "s1".into(),
                words: "first try".into(),
                mode: DoorSayMode::Steer,
                idle: false,
                throw: Some("t1".into()),
            });
            ws.send(Message::text(serde_json::to_string(&first).unwrap()))
                .await
                .unwrap();

            let mut first_refused = None;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
                if let PluginFrame::Answer {
                    id,
                    ok,
                    refused,
                    error,
                } = frame
                    && id == "s1"
                {
                    assert!(ok.is_none(), "startup exit must not reply Taken: {ok:?}");
                    first_refused = Some((refused, error));
                    break;
                }
            }
            let (refused, error) = first_refused.expect("expected refusal for s1");
            assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
            let err_line = error.unwrap_or_default();
            assert!(
                err_line.contains("Session ID") && err_line.contains("already in use"),
                "expected stderr detail in refusal error, got: {err_line}"
            );

            // Second try boots cleanly and replies Taken + settles.
            let second = RuntimeFrame::Ask(Ask::Say {
                id: "s2".into(),
                words: "second try".into(),
                mode: DoorSayMode::Steer,
                idle: false,
                throw: Some("t2".into()),
            });
            ws.send(Message::text(serde_json::to_string(&second).unwrap()))
                .await
                .unwrap();

            let mut second_taken = false;
            let mut second_settled = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
                match frame {
                    PluginFrame::Answer {
                        id,
                        ok,
                        refused,
                        error,
                    } if id == "s2" => {
                        assert!(refused.is_none(), "unexpected refusal: {refused:?} {error:?}");
                        let said: DoorSaid = serde_json::from_value(ok.unwrap()).unwrap();
                        assert!(said.taken_at.is_some());
                        second_taken = true;
                    }
                    PluginFrame::State { state }
                        if state.settled.iter().any(|s| s.says.iter().any(|x| x == "s2")) =>
                    {
                        let s2 = state
                            .settled
                            .iter()
                            .find(|s| s.says.iter().any(|x| x == "s2"))
                            .unwrap();
                        assert!(!s2.failed);
                        second_settled = true;
                        break;
                    }
                    _ => {}
                }
            }
            assert!(second_taken && second_settled);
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
            bare_file: None,
            bare_tools: steery_sdk::wire::harness::BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep(turn).await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn frame_1_result_error_refuses_say_with_start_failed_instead_of_taken() {
        let dir = crate::registry::tests::Scratch::new("door-frame1-result-err");
        let binary = dir.path().join("claude");
        crate::tests::stand_in(
            &binary,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*)
      printf '%s\n' '{"type":"result","subtype":"error_during_execution","is_error":true,"errors":["Invalid model requested"]}'
      ;;
  esac
done
"#,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _hello = ws.next().await.unwrap().unwrap();
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
                call_details: true,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();

            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s1".into(),
                    words: "hello".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: Some("t1".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
                if let PluginFrame::Answer {
                    id,
                    ok,
                    refused,
                    error,
                } = frame
                    && id == "s1"
                {
                    assert!(ok.is_none(), "frame-1 result error must not confirm Taken: {ok:?}");
                    assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
                    assert!(
                        error.unwrap_or_default().contains("Invalid model requested"),
                        "expected result error message in refusal"
                    );
                    break;
                }
            }

            // Door stays alive after frame-1 result error and answers subsequent asks.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Compact {
                    id: "c1".into(),
                    before: 0,
                    summary: String::new(),
                    least: 0,
                }))
                    .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } =
                    serde_json::from_str(text.as_str()).unwrap()
                    && id == "c1"
                {
                    assert!(ok.is_some());
                    break;
                }
            }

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
            model: Some("claude-opus-4-7".into()),
            thinking: Some("xhigh".into()),
            reads: Vec::new(),
            bare: None,
            bare_file: None,
            bare_tools: steery_sdk::wire::harness::BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep(turn).await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn held_start_turn_error_replies_start_failed_without_crashing_keep_and_pick_clears_thinking() {
        let dir = crate::registry::tests::Scratch::new("door-held-start-err");
        let binary = dir.path().join("claude");
        let binary_for_server = binary.clone();
        crate::tests::stand_in(
            &binary,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"user"'*)
      printf '%s\n' '{"type":"stream_event","event":{"type":"message_start","message":{"id":"m1"}}}'
      ;;
    *'"subtype":"interrupt"'*)
      exit 0
      ;;
  esac
done
"#,
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _hello = ws.next().await.unwrap().unwrap();
            let welcome = RuntimeFrame::Welcome {
                door: door::DOOR,
                entries: None,
                live: true,
                program_status: false,
                dialog: false,
                call_details: true,
            };
            ws.send(Message::text(serde_json::to_string(&welcome).unwrap()))
                .await
                .unwrap();

            // 1. Verify Ask::Pick clears stale thinking on model change, keeps on same model.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-same".into(),
                    model: Some("claude-opus-4-7".into()),
                    thinking: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } =
                    serde_json::from_str(text.as_str()).unwrap()
                    && id == "p-same"
                {
                    let ok = ok.unwrap();
                    assert_eq!(ok["model"], "claude-opus-4-7");
                    assert_eq!(ok["thinking"], "xhigh");
                    break;
                }
            }

            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-diff".into(),
                    model: Some("claude-opus-4-6".into()),
                    thinking: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } =
                    serde_json::from_str(text.as_str()).unwrap()
                    && id == "p-diff"
                {
                    let ok = ok.unwrap();
                    assert_eq!(ok["model"], "claude-opus-4-6");
                    assert!(
                        ok.get("thinking").is_none_or(Value::is_null),
                        "model switch must clear stale thinking, got: {ok:?}"
                    );
                    break;
                }
            }

            // 2. Start turn 1 so the door is busy.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s1".into(),
                    words: "work".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } =
                    serde_json::from_str(text.as_str()).unwrap()
                    && id == "s1"
                {
                    assert!(ok.unwrap().get("taken_at").is_some());
                    break;
                }
            }

            // Remove the claude binary so respawning for held steer s2 fails in start_turn.
            let _ = std::fs::remove_file(&binary_for_server);
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s2".into(),
                    words: "steer".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();

            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer {
                    id, ok, refused, ..
                } = serde_json::from_str(text.as_str()).unwrap()
                    && id == "s2"
                {
                    assert!(ok.is_none());
                    assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
                    break;
                }
            }

            // Door must still be alive (did not crash keep()).
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Compact {
                    id: "c1".into(),
                    before: 0,
                    summary: String::new(),
                    least: 0,
                }))
                    .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } =
                    serde_json::from_str(text.as_str()).unwrap()
                    && id == "c1"
                {
                    assert!(ok.is_some());
                    break;
                }
            }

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
            model: Some("claude-opus-4-7".into()),
            thinking: Some("xhigh".into()),
            reads: Vec::new(),
            bare: None,
            bare_file: None,
            bare_tools: steery_sdk::wire::harness::BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep(turn).await;
        server.await.unwrap();
    }
}
