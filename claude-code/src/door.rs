//! A kept Claude Code turn behind Steery's plugin door (`Stdin::Held`, PROTOCOL.md §4.4):
//! keeps one warm `claude -p --input-format stream-json --output-format stream-json` process
//! alive across turns under `BareTools::None` (`--tools ""`, zero MCP servers, no
//! `CLAUDE.md` or auto-memory), streams `stream_event` text and thinking deltas over
//! `PluginFrame::Live` at 16 ms cadence, persists the Claude Code transcript so `--resume`
//! survives model switches or process restarts, and answers `Ask::Say`, `Ask::Pick`,
//! `Ask::Stop`, `Ask::Force`, and `Ask::Compact`.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use steery_driver_common::door::{
    DIAL_WITHIN, Heard, Hello, KeptDoor, Said, SayCheck, ask_id, compacted_value, link,
    picked_value, stopped_value, taken_value,
};
use steery_driver_common::live::LiveStream;
use steery_driver_common::live_call;
use steery_driver_common::time::now_ms;
use steery_sdk::refusal;
use steery_sdk::start::{AsyncChild, Command, Stdio};
use steery_sdk::wire::door::{Ask, DoorSayMode, LiveStop};
use steery_sdk::wire::harness::{
    Act, BareTools, LiveCall, LiveEnded, LiveRetry, LiveSettled, LiveState, LiveTurn, Voice,
};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};
use tokio::net::unix::pipe::{Receiver, Sender};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::turn::{BYPASS_FLAG, ClaudeIsolation, EFFORT, IsolationMode, Turn, efforts};

const INTERRUPT_WITHIN: Duration = Duration::from_millis(1500);
const STDERR_KEPT: usize = 20;
const STDERR_SAID: usize = 3;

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
        let (home, root) = crate::turn::claude_home_and_root()?;
        Self::spawn_in(spec, &home, &root)
    }

    fn spawn_in(spec: &ChildSpec, home: &Path, root: &Path) -> Result<Self, String> {
        let begun = spec.begun(Some(root));
        let mut command = Command::new(&spec.binary);
        for (name, _) in std::env::vars_os() {
            if let Some(name) = name.to_str()
                && (matches!(name, "OMPCODE" | "CLAUDECODE") || name.starts_with("PI_"))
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
        let mode = if toolless_bare {
            IsolationMode::ToollessBare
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
            if spec.is_bare {
                IsolationMode::BareShell {
                    add_bare_flags: true,
                }
            } else {
                IsolationMode::Standard
            }
        };
        crate::turn::apply_claude_isolation(
            &mut command,
            &ClaudeIsolation {
                home,
                root,
                folder: spec.folder.as_deref(),
                steery_config: spec.steery_config.as_deref(),
                session_id: Some(&spec.session_id),
                heard: None,
                keyed: spec.keyed,
                mode,
            },
        )?;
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

struct Copy {
    spec: ChildSpec,
    active_root: PathBuf,
    child: Option<ClaudeChild>,
    child_dirty: bool,
    turn_seq: u64,
    interrupt_seq: u64,
    began: u64,
    turn: Option<ActiveTurn>,
    door: KeptDoor,
}

impl Copy {
    fn new(
        spec: ChildSpec,
        active_root: PathBuf,
        child: Option<ClaudeChild>,
        began: u64,
        live_welcomed: Arc<AtomicBool>,
        out: mpsc::UnboundedSender<String>,
        state: watch::Sender<LiveState>,
    ) -> Self {
        Self {
            spec,
            active_root,
            child,
            child_dirty: false,
            turn_seq: 0,
            interrupt_seq: 0,
            began,
            turn: None,
            door: KeptDoor::new(live_welcomed, out, state),
        }
    }

    fn idle(&self) -> bool {
        self.turn.is_none() && self.door.held.is_empty()
    }

    fn live_flush_at(&self) -> Option<Instant> {
        self.door
            .streams_live()
            .then(|| {
                self.turn
                    .as_ref()
                    .and_then(|t| t.live.next_flush_at())
                    .map(Instant::from_std)
            })
            .flatten()
    }

    fn flush_live(&mut self) {
        if !self.door.streams_live() {
            return;
        }
        let frame = self
            .turn
            .as_mut()
            .and_then(|t| t.live.flush(now_ms(), std::time::Instant::now()));
        if let Some(frame) = frame {
            self.door.send_frame(frame);
        }
    }

    fn publish(&self) {
        let state = LiveState {
            turn: self.turn.as_ref().map(|t| LiveTurn {
                began_at: t.began_at,
                says: t.says.clone(),
            }),
            idle: Some(self.idle()),
            pending: (!self.door.held.is_empty()).then_some(true),
            typing: Some(false),
            retrying: self.turn.as_ref().is_some_and(|t| t.retry.is_some()),
            retry: self.turn.as_ref().and_then(|t| t.retry.clone()),
            model: self.spec.model.clone(),
            thinking: self.spec.thinking.clone(),
            calls: self.door.calls.clone(),
            ended: self.door.ended.iter().cloned().collect(),
            settled: self.door.settled.iter().cloned().collect(),
            ..LiveState::default()
        };
        self.door.publish(state);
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
        if let Some(turn) = self.turn.as_ref() {
            let ids = turn.says.clone();
            self.door.confirm_starting(&ids, now_ms());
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
        if child_ready {
            self.door.mark_taken(&ids, at);
        } else {
            self.door.mark_starting(&ids, at);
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
        self.door.parked = false;
        self.publish();
        Ok(())
    }

    async fn start_held(&mut self) -> Result<(), String> {
        let (held, ids) = self.door.take_held();
        if let Err(why) = self.start_turn(held).await {
            let word = crate::agents::refusal_of(&why);
            self.door.fail_says_with(&ids, word, &why);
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
            .chain(self.door.stops.iter().map(|(_, at)| *at))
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
        self.door.resolve_stops(stopped);
        if !self.door.parked && !self.door.ending && !self.door.held.is_empty() {
            let _ = self.start_held().await;
        } else if !self.door.ending {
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
        let dropped_starting = !was_ready && self.door.drop_starting(&turn.says);
        let at = now_ms();
        if self.door.streams_live() {
            self.door.send_frames(turn.live.finish_all(
                LiveStop::Aborted,
                at,
                std::time::Instant::now(),
            ));
        }
        self.door.calls.clear();
        if !dropped_starting {
            self.door.push_settled(LiveSettled {
                began_at: turn.began_at,
                at,
                says: turn.says,
                failed: false,
                error: None,
            });
        }
        self.publish();
        true
    }

    async fn end(&mut self) {
        self.door.ending = true;
        self.door.drop_held();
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
            Some("system") if frame.get("subtype").and_then(Value::as_str) == Some("init") => {
                if let Some(cwd) = frame
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let path = PathBuf::from(cwd);
                    if path.is_dir() {
                        if self.spec.worktree && path != self.spec.cwd {
                            self.spec.worktree = false;
                        }
                        self.spec.cwd = path;
                    }
                }
            }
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
        let streams = self.door.streams_live();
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
                    self.door.send_frames(ended);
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
                            self.door.send_frame(frame);
                        }
                        if !id.is_empty() && !self.door.calls.iter().any(|c| c.id == id) {
                            let (group, server) = live_call::classify_tool(&tool);
                            self.door.calls.push(LiveCall {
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
                    self.door.send_frame(frame);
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
                        self.door.send_frame(frame);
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
        if let Some(existing) = self.door.calls.iter_mut().find(|c| c.id == id) {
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
            self.door.calls.push(LiveCall {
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
            if let Some(pos) = self.door.calls.iter().position(|c| c.id == id) {
                self.door.calls.remove(pos);
                self.door.push_ended(LiveEnded {
                    id: id.to_owned(),
                    at: now,
                });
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
        if self.door.streams_live() {
            self.door.send_frames(frames);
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
                if matches!(self.door.said.get(id), Some(Said::Starting(_))) {
                    failed_starts.push(id.clone());
                }
            }
        }
        if !failed_starts.is_empty() {
            let reason = error.as_deref().unwrap_or("the turn failed");
            let word = crate::agents::refusal_of(reason);
            self.door.fail_says_with(&failed_starts, word, reason);
            self.door.calls.clear();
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
            if self.door.streams_live() {
                self.door.send_frames(turn.live.finish_all(
                    stop,
                    at,
                    std::time::Instant::now(),
                ));
            }
            self.door.calls.clear();
            self.door.push_settled(LiveSettled {
                began_at: turn.began_at,
                at,
                says: turn.says,
                failed: is_error,
                error,
            });
        }
        self.door.resolve_stops(true);
        if self.child_dirty && !self.door.ending {
            let _ = self.respawn_child().await;
        }
        if self.door.parked || self.door.ending {
            self.door.drop_held();
        } else if !self.door.held.is_empty() {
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
                    if matches!(self.door.said.get(id), Some(Said::Starting(_))) {
                        failed_starts.push(id.clone());
                    }
                }
            }
            if !failed_starts.is_empty() {
                let word = crate::agents::refusal_of(&error);
                self.door.fail_says_with(&failed_starts, word, &error);
                self.door.calls.clear();
            } else {
                let at = now_ms();
                if self.door.streams_live() {
                    self.door.send_frames(turn.live.finish_all(
                        LiveStop::Error,
                        at,
                        std::time::Instant::now(),
                    ));
                }
                self.door.calls.clear();
                self.door.push_settled(LiveSettled {
                    began_at: turn.began_at,
                    at,
                    says: turn.says,
                    failed: true,
                    error: Some(error),
                });
            }
            self.door.resolve_stops(true);
            if !self.door.parked && !self.door.ending && !self.door.held.is_empty() {
                let _ = self.start_held().await;
            }
            self.publish();
        }
    }

    async fn ask(&mut self, ask: Ask) -> Result<(), String> {
        let id = ask_id(&ask).to_owned();
        if self.door.replay_cached(&ask) || self.door.check_ending(&id) {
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
                if self.door.check_say(
                    &id,
                    &words,
                    idle,
                    self.idle(),
                    "Claude Code",
                    throw.as_deref(),
                ) == SayCheck::Handled
                {
                    return Ok(());
                }
                if self.turn.is_none() {
                    match self.start_turn(vec![(id.clone(), words)]).await {
                        Ok(()) => match self.door.said.get(&id) {
                            Some(Said::Taken(q, t)) => {
                                self.door.reply(&id, Ok(taken_value(*q, *t)));
                            }
                            Some(Said::Starting(_)) => {
                                self.door.owed.push((id.clone(), id));
                            }
                            _ => {}
                        },
                        Err(why) => {
                            let word = crate::agents::refusal_of(&why);
                            self.door
                                .fail_says_with(std::slice::from_ref(&id), word, &why);
                            self.door.reply(&id, Err((word, why)));
                        }
                    }
                } else if mode == DoorSayMode::Steer {
                    // Force-steer immediately over stream-json `interrupt` on the warm
                    // process (falling back to kill+respawn only past INTERRUPT_WITHIN).
                    self.door.hold_steer(id, words, now_ms(), None);
                    self.request_interrupt().await;
                    self.publish();
                } else {
                    self.door.queue_say(id, words, now_ms());
                    self.publish();
                }
            }
            Ask::Pick {
                model, thinking, ..
            } => {
                if let Some(picked) = model.as_deref()
                    && let Err(why) = crate::drive::validate_model(&self.active_root, Some(picked))
                {
                    self.door.reply(&id, Err((refusal::MODEL_MISSING, why)));
                    return Ok(());
                }
                let effective_model = model.as_deref().or(self.spec.model.as_deref());
                if let Some(level) = thinking.as_deref() {
                    if !EFFORT.contains(&level) {
                        self.door.reply(
                            &id,
                            Err((
                                refusal::SELECTION_UNSUPPORTED,
                                format!("Claude Code does not take the effort {level}"),
                            )),
                        );
                        return Ok(());
                    }
                    if let Some(m) = effective_model
                        && !efforts(m).contains(&level)
                    {
                        self.door.reply(
                            &id,
                            Err((
                                refusal::SELECTION_UNSUPPORTED,
                                format!("{m} does not take the effort {level}"),
                            )),
                        );
                        return Ok(());
                    }
                }
                let prev_model = self.spec.model.clone();
                let prev_thinking = self.spec.thinking.clone();
                let prev_dirty = self.child_dirty;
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
                            self.spec.model = prev_model;
                            self.spec.thinking = prev_thinking;
                            self.child_dirty = prev_dirty;
                            self.publish();
                            let word = crate::agents::refusal_of(&why);
                            self.door.reply(&id, Err((word, why)));
                            return Ok(());
                        }
                    } else {
                        self.child_dirty = true;
                    }
                }
                self.publish();
                self.door.reply(
                    &id,
                    Ok(picked_value(
                        self.spec.model.clone(),
                        self.spec.thinking.clone(),
                    )),
                );
            }
            Ask::Stop { say, .. } => {
                let Some(turn) = &self.turn else {
                    self.door.reply(&id, Ok(stopped_value(false)));
                    return Ok(());
                };
                if let Some(say) = &say
                    && !turn.says.iter().any(|b| b == self.door.say(say))
                {
                    self.door.reply(
                        &id,
                        Err((
                            refusal::OTHER_TURN,
                            "the running turn is not one that the say began".into(),
                        )),
                    );
                    return Ok(());
                }
                if say.is_none() {
                    self.door.parked = true;
                }
                self.door.stops.push((id, Instant::now() + INTERRUPT_WITHIN));
                self.request_interrupt().await;
            }
            Ask::Force { say, .. } => {
                if !self.door.promote_forced(&id, &say) {
                    return Ok(());
                }
                if self.turn.is_none() {
                    if let Err(why) = self.start_held().await {
                        let word = crate::agents::refusal_of(&why);
                        self.door.reply(&id, Err((word, why)));
                        return Ok(());
                    }
                    self.door.reply(&id, Ok(stopped_value(false)));
                } else {
                    self.door.stops.push((id, Instant::now() + INTERRUPT_WITHIN));
                    self.request_interrupt().await;
                }
            }
            Ask::Compact { .. } => {
                let answer = match self.turn {
                    Some(_) => Err((
                        steery_driver_common::door::HARNESS_BUSY,
                        "Claude Code runs a turn of the conversation".into(),
                    )),
                    None => Ok(compacted_value(self.began)),
                };
                self.door.reply(&id, answer);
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
    let (_home, active_root) = crate::turn::claude_home_and_root()?;
    keep_in(turn, active_root).await
}

async fn keep_in(turn: Turn, active_root: PathBuf) -> Result<(), String> {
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
    if turn.act == Act::Continue {
        crate::registry::register_steery_session(&active_root, &session_id)?;
    }
    let (model, thinking) = crate::turn::recover_selection(
        turn.act,
        source_for_recovery,
        turn.model,
        turn.thinking,
        Some(&active_root),
    );
    crate::drive::validate_model(&active_root, model.as_deref())?;
    crate::registry::register_steery_session(&active_root, &session_id)?;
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
        active_root,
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
            harness: "claude-code".into(),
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
                Some(Heard::Gone(why)) => break Err(format!("{}: the door closed: {why}", refusal::UNCLASSIFIED)),
                None => break Err(format!("{}: the door's link ended", refusal::UNCLASSIFIED)),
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

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use steery_sdk::wire::door::{self, DoorMode, DoorSaid, PluginFrame, RuntimeFrame};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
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
                if let PluginFrame::State { state } = serde_json::from_str(&text).unwrap()
                    && state.settled.len() >= 3
                {
                    settled = state.settled;
                    break;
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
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

        // Registered Steery sdk-cli transcripts (with no steery-delivery: marker) are
        // recovered through the single authoritative Store::transcript ownership rule, and
        // efforts(m) filters out levels unsupported by the model (xhigh on 4.6). Unregistered
        // sdk-cli transcripts remain excluded.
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
        assert_eq!(
            crate::turn::recover_selection(Act::Continue, Some(sdk_sid), None, None, Some(&root)),
            (None, None),
            "unregistered sdk-cli transcript must not be recovered"
        );
        crate::registry::register_steery_session(&root, sdk_sid).unwrap();
        let (model, thinking) =
            crate::turn::recover_selection(Act::Continue, Some(sdk_sid), None, None, Some(&root));
        assert_eq!(model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(thinking, None, "xhigh is unsupported on claude-opus-4-6");

        let sdk_sid2 = "01a2a827-0e2d-73d3-93d2-0482826ef20d";
        crate::registry::register_steery_session(&root, sdk_sid2).unwrap();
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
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
        let _ = keep_in(turn, dir.path().join(".claude")).await;
        server.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn door_spawn_uses_0600_settings_file_and_never_leaks_secret_steery_env() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::registry::tests::Scratch::new("door-settings-file");
        let binary = dir.path().join("claude");
        let argv_file = dir.path().join("argv.txt");
        let env_file = dir.path().join("env.txt");
        crate::tests::stand_in(
            &binary,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" > '{argv}'\n\
                 env > '{env}'\n\
                 while IFS= read -r line; do :; done\n",
                argv = argv_file.display(),
                env = env_file.display(),
            ),
        );

        let secret_vars = [
            ("STEERY_OMP_GATEWAY_KEY", "secret-omp-key-123"),
            ("STEERY_PI_GATEWAY_KEY", "secret-pi-key-456"),
            ("STEERY_DOOR", "ws://127.0.0.1:9999/t/secret-door-tok/door"),
            ("STEERY_KEY", "secret-runtime-key"),
            ("STEERY_LEAD", "claude-code:leaked-lead"),
            ("STEERY_STARTED", "99:turn@t-door"),
        ];
        let saved: Vec<(&str, Option<std::ffi::OsString>)> = secret_vars
            .iter()
            .map(|(k, _)| (*k, std::env::var_os(k)))
            .collect();
        unsafe {
            for (k, v) in secret_vars {
                std::env::set_var(k, v);
            }
        }

        let spec = ChildSpec {
            binary,
            cwd: dir.path().to_path_buf(),
            reads: Vec::new(),
            system: None,
            is_bare: false,
            bare_tools: BareTools::Shell,
            worktree: false,
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
            keyed: false,
            act: Act::New,
            source_id: None,
            session_id: "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5d".into(),
            has_transcript: false,
            model: Some("sonnet".into()),
            thinking: None,
        };
        let spawned = ClaudeChild::spawn(&spec);

        unsafe {
            for (k, v) in saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }

        let child = spawned.expect("door child spawns");
        for _ in 0..50 {
            if argv_file.is_file() && env_file.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        child.kill().await;

        let argv_lines: Vec<String> = std::fs::read_to_string(&argv_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let settings_idx = argv_lines
            .iter()
            .position(|a| a == "--settings")
            .expect("door launch passes --settings");
        let settings_arg = &argv_lines[settings_idx + 1];
        assert!(
            !settings_arg.trim_start().starts_with('{'),
            "--settings must pass a file path, not inline JSON: {settings_arg}"
        );
        let settings_path = Path::new(settings_arg);
        assert_eq!(
            std::fs::metadata(settings_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "settings file must be mode 0600"
        );
        let settings_doc: Value =
            serde_json::from_str(&std::fs::read_to_string(settings_path).unwrap()).unwrap();
        assert_eq!(settings_doc["crossSessionInbound"], "accept");
        assert_eq!(settings_doc["env"]["STEERY_STARTED"], "99:turn@t-door");
        for secret in [
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_DOOR",
            "STEERY_KEY",
            "STEERY_LEAD",
        ] {
            assert!(
                settings_doc["env"].get(secret).is_none(),
                "{secret} leaked into settings file"
            );
        }

        let raw_argv = argv_lines.join(" ");
        let raw_env = std::fs::read_to_string(&env_file).unwrap();
        for forbidden in [
            "secret-omp-key-123",
            "secret-pi-key-456",
            "secret-door-tok",
            "secret-runtime-key",
            "leaked-lead",
        ] {
            assert!(!raw_argv.contains(forbidden), "argv leaked {forbidden}");
            assert!(!raw_env.contains(forbidden), "child env leaked {forbidden}");
        }
    }

    /// `door::keep` durably registers its `session_id` under `<root>/sessions/steery/<id>`
    /// before spawning `ClaudeChild`, so an `sdk-cli` transcript without any `steery-delivery:`
    /// marker is immediately owned and visible across `list`, `locate`, `transcript`,
    /// `receipt/mark`, and `recover_selection`.
    #[tokio::test]
    async fn kept_door_registers_steery_ownership_before_delivery_marker() {
        let dir = crate::registry::tests::Scratch::new("door-registers-ownership");
        let root = dir.path().join(".claude");
        std::fs::create_dir_all(root.join("projects/-tmp-work")).unwrap();
        let binary = dir.path().join("claude");
        crate::tests::stand_in(&binary, "#!/bin/sh\nwhile IFS= read -r _; do :; done\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");
        let root_for_server = root.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = match ws.next().await.unwrap().unwrap() {
                Message::Text(text) => text,
                other => panic!("expected Hello text frame, got {other:?}"),
            };
            let PluginFrame::Hello {
                session_id: session,
                ..
            } = serde_json::from_str::<PluginFrame>(first.as_str()).unwrap()
            else {
                panic!("expected Hello frame");
            };
            assert!(
                crate::registry::is_steery_session(&root_for_server, &session),
                "door::keep must register session before Hello/turn"
            );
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
            let close = CloseFrame {
                code: CloseCode::from(4410),
                reason: "done".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
            session
        });

        let turn = Turn {
            binary,
            act: Act::New,
            id: None,
            worktree: false,
            model: None,
            thinking: None,
            reads: Vec::new(),
            bare: Some("bare".into()),
            bare_file: None,
            bare_tools: BareTools::None,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep_in(turn, root.clone()).await;
        let session = server.await.unwrap();

        let transcript = root.join(format!("projects/-tmp-work/{session}.jsonl"));
        std::fs::write(
            &transcript,
            concat!(
                r#"{"type":"user","uuid":"u1","entrypoint":"sdk-cli","cwd":"/tmp/work","timestamp":"2026-12-24T14:05:16.000Z","message":{"role":"user","content":"Hello with no delivery tag"}}"#,
                "\n",
                r#"{"type":"assistant","uuid":"a1","entrypoint":"sdk-cli","cwd":"/tmp/work","timestamp":"2026-12-24T14:05:18.000Z","message":{"id":"m1","role":"assistant","model":"claude-opus-5-5","content":[{"type":"text","text":"ok"}]},"effort":"max"}"#,
                "\n"
            ),
        )
        .unwrap();
        let store = crate::transcripts::Store::new(root.clone());
        let listed = store.list(steery_sdk::wire::harness::List {
            seen_since: None,
            transcripts: Vec::new(),
            after: None,
        });
        assert!(listed.excluded.is_empty());
        assert_eq!(listed.sessions.len(), 1);
        assert_eq!(listed.sessions[0].external_id, session);
        assert_eq!(store.session(&session).unwrap().external_id, session);
        assert_eq!(store.transcript(&session).unwrap(), transcript);
        assert!(
            crate::drive::mark(
                &root,
                &store,
                steery_sdk::wire::harness::ReceiptMark {
                    external_id: session.clone(),
                },
            )
            .is_ok()
        );
        assert_eq!(
            crate::turn::recover_selection(
                Act::Continue,
                Some(&session),
                None,
                None,
                Some(&root),
            ),
            (Some("claude-opus-5-5".into()), Some("max".into()))
        );
    }

    #[test]
    fn claude_isolation_fails_closed_when_home_or_root_fails() {
        assert!(
            crate::turn::claude_home_and_root_with(None, |_| Ok(PathBuf::from("/unused"))).is_err(),
            "missing HOME must fail closed"
        );
        assert!(
            crate::turn::claude_home_and_root_with(
                Some(std::ffi::OsString::from("")),
                |_| Ok(PathBuf::from("/unused")),
            )
            .is_err(),
            "empty HOME must fail closed"
        );
        let err = crate::turn::claude_home_and_root_with(
            Some(std::ffi::OsString::from("/tmp/fake-home")),
            |_| Err("relative/claude must be an absolute path".into()),
        )
        .unwrap_err();
        assert!(err.contains("absolute path"), "unexpected error: {err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn door_toolless_bare_projects_home_without_agents() {
        let dir = crate::registry::tests::Scratch::new("door-toolless-home");
        let fake_home = dir.path().join("real-home");
        std::fs::create_dir_all(fake_home.join(".agents/skills")).unwrap();
        std::fs::create_dir_all(fake_home.join(".claude")).unwrap();
        std::fs::write(fake_home.join(".agents/skills/ambient.md"), "leak").unwrap();
        let turn_folder = dir.path().join("turn");
        std::fs::create_dir_all(&turn_folder).unwrap();

        let binary = dir.path().join("claude");
        let home_file = dir.path().join("child-home.txt");
        crate::tests::stand_in(
            &binary,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$HOME\" > '{}'\nwhile IFS= read -r _; do :; done\n",
                home_file.display()
            ),
        );

        let spec = ChildSpec {
            binary,
            cwd: dir.path().to_path_buf(),
            reads: Vec::new(),
            system: Some("bare".into()),
            is_bare: true,
            bare_tools: BareTools::None,
            worktree: false,
            steery_config: None,
            folder: Some(turn_folder.clone()),
            keyed: false,
            act: Act::New,
            source_id: None,
            session_id: "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5e".into(),
            has_transcript: false,
            model: Some("haiku".into()),
            thinking: None,
        };
        let child = ClaudeChild::spawn_in(&spec, &fake_home, &fake_home.join(".claude"))
            .expect("toolless_bare child spawns");
        for _ in 0..50 {
            if home_file.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        child.kill().await;

        let child_home = PathBuf::from(std::fs::read_to_string(&home_file).unwrap());
        assert_eq!(child_home, turn_folder.join("home"));
        assert!(
            child_home.join(".agents").symlink_metadata().is_err(),
            "toolless_bare projected HOME must exclude .agents"
        );
        assert!(
            child_home.join(".claude").symlink_metadata().is_ok(),
            "toolless_bare projected HOME must preserve .claude"
        );
    }

    #[tokio::test]
    async fn door_worktree_captures_system_init_cwd_for_respawn() {
        let dir = crate::registry::tests::Scratch::new("door-worktree-cwd");
        let worktree_dir = dir.path().join("created-worktree");
        std::fs::create_dir_all(&worktree_dir).unwrap();
        let binary = dir.path().join("claude");
        let spawn_log = dir.path().join("spawns.log");
        crate::tests::stand_in(
            &binary,
            &format!(
                r#"#!/bin/sh
printf '%s|%s\n' "$(pwd)" "$*" >> '{log}'
while IFS= read -r line; do
  printf '%s\n' '{{"type":"system","subtype":"init","cwd":"{wt}"}}'
  printf '%s\n' '{{"type":"result","is_error":false,"subtype":"success"}}'
done
"#,
                log = spawn_log.display(),
                wt = worktree_dir.display(),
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

            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s1".into(),
                    words: "hello worktree".into(),
                    mode: DoorSayMode::Queue,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::State { state } = serde_json::from_str(&text).unwrap()
                    && !state.settled.is_empty()
                {
                    break;
                }
            }

            // Trigger respawn via Ask::Pick and verify the respawned process runs in worktree_dir.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p1".into(),
                    model: Some("claude-sonnet-4-6".into()),
                    thinking: Some("high".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "p1"
                {
                    assert!(ok.is_some());
                    break;
                }
            }

            // Run a second turn on the respawned child so it is guaranteed to execute and log its cwd.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s2".into(),
                    words: "second turn in worktree".into(),
                    mode: DoorSayMode::Queue,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::State { state } = serde_json::from_str(&text).unwrap()
                    && state.settled.len() >= 2
                {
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
            worktree: true,
            model: Some("claude-opus-4-6".into()),
            thinking: None,
            reads: Vec::new(),
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep_in(turn, dir.path().join(".claude")).await;
        server.await.unwrap();

        let lines: Vec<String> = std::fs::read_to_string(&spawn_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(lines.len(), 2, "expected initial spawn + respawn: {lines:?}");
        assert!(
            lines[0].contains(" -w "),
            "initial worktree spawn must pass -w: {}",
            lines[0]
        );
        let (respawn_cwd, respawn_args) = lines[1].split_once('|').unwrap();
        assert_eq!(
            Path::new(respawn_cwd).canonicalize().unwrap(),
            worktree_dir.canonicalize().unwrap(),
            "respawn must run inside system/init worktree cwd"
        );
        assert!(
            !respawn_args.contains(" -w "),
            "respawn inside worktree must not pass -w again: {respawn_args}"
        );
        assert!(
            respawn_args.contains("--resume"),
            "respawn must resume the conversation: {respawn_args}"
        );
    }

    #[tokio::test]
    async fn door_pick_validates_thinking_and_model_and_rolls_back_on_respawn_error() {
        let dir = crate::registry::tests::Scratch::new("door-pick-validate");
        let root = dir.path().join(".claude");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"availableModels":["claude-opus-4-6","claude-sonnet-4-6","claude-haiku-4-5-20251001"]}"#,
        )
        .unwrap();
        let binary = dir.path().join("claude");
        let binary_for_server = binary.clone();
        crate::tests::stand_in(&binary, "#!/bin/sh\nwhile IFS= read -r _; do :; done\n");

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

            // 1. Disallowed model rejected with MODEL_MISSING.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-bad-model".into(),
                    model: Some("claude-nonexistent".into()),
                    thinking: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, refused, .. } =
                    serde_json::from_str(&text).unwrap()
                    && id == "p-bad-model"
                {
                    assert_eq!(refused.as_deref(), Some(refusal::MODEL_MISSING));
                    break;
                }
            }

            // 2. Unknown thinking level rejected with SELECTION_UNSUPPORTED.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-bad-effort".into(),
                    model: None,
                    thinking: Some("turbo".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, refused, .. } =
                    serde_json::from_str(&text).unwrap()
                    && id == "p-bad-effort"
                {
                    assert_eq!(refused.as_deref(), Some(refusal::SELECTION_UNSUPPORTED));
                    break;
                }
            }

            // 3. Effort unsupported by target model (`xhigh` on 4-6, `high` on haiku-4-5) rejected.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-unsupported-46".into(),
                    model: None,
                    thinking: Some("xhigh".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, refused, .. } =
                    serde_json::from_str(&text).unwrap()
                    && id == "p-unsupported-46"
                {
                    assert_eq!(refused.as_deref(), Some(refusal::SELECTION_UNSUPPORTED));
                    break;
                }
            }

            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-unsupported-haiku".into(),
                    model: Some("claude-haiku-4-5-20251001".into()),
                    thinking: Some("high".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, refused, .. } =
                    serde_json::from_str(&text).unwrap()
                    && id == "p-unsupported-haiku"
                {
                    assert_eq!(refused.as_deref(), Some(refusal::SELECTION_UNSUPPORTED));
                    break;
                }
            }

            // 4. Respawn failure rolls back spec.model and spec.thinking to prior values.
            std::fs::remove_file(&binary_for_server).unwrap();
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-respawn-fail".into(),
                    model: Some("claude-sonnet-4-6".into()),
                    thinking: Some("low".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, refused, .. } =
                    serde_json::from_str(&text).unwrap()
                    && id == "p-respawn-fail"
                {
                    assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
                    break;
                }
            }

            // Query current selection via no-op Pick and verify rollback preserved original values.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-check".into(),
                    model: None,
                    thinking: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "p-check"
                {
                    let ok = ok.unwrap();
                    assert_eq!(ok["model"], "claude-opus-4-6");
                    assert_eq!(ok["thinking"], "high");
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
            model: Some("claude-opus-4-6".into()),
            thinking: Some("high".into()),
            reads: Vec::new(),
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.path().to_path_buf()),
        };
        let _ = keep_in(turn, root).await;
        server.await.unwrap();
    }
}
