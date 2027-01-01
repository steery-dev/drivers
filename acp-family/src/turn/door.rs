//! A turn kept past its words: the copy of a conversation behind Steery's plugin door
//! (PROTOCOL.md §4.4), for a harness that loads no plugin of Steery's. The runtime starts it
//! held (`Stdin::Held`). It opens the conversation in the harness's ACP server, dials the
//! door as that conversation's copy (`mode: rpc`, its own pid), and stays until the runtime
//! ends it. Every word comes through the door.
//!
//! The harness runs one prompt of a session at a time, and a second prompt aborts the one
//! that runs. So words said while a turn runs, `steer` or `queue`, are held here
//! (`{queued_at}`), and go in together as the next prompt once that turn ends. The copy
//! keeps no records of its own: it answers a welcome that asks for entries with `lost`,
//! and the runtime reads the harness's transcript. It streams `live` frames (`Voice::Agent`
//! and `Voice::Thought`) over the door when the runtime welcomes them. It runs no compaction of
//! Steery's: it answers `compact` with what it would keep. Steery's own hooks of the harness
//! make a turn go on at its end, so the copy sends no `settle`.

use std::collections::HashMap;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde_json::{Value, json};
use steery_driver_common::door::{
    DIAL_WITHIN, Heard, Hello, KeptDoor, Said, SayCheck, ask_id, compacted_value, link,
    picked_value, stopped_value, taken_value,
};
use steery_driver_common::live::LiveStream;
use steery_driver_common::live_call;
use steery_sdk::refusal;
use steery_sdk::wire::door::{
    self, Ask, DoorCompacted, DoorSayMode, LiveStop, PluginFrame, RuntimeFrame,
};
use steery_sdk::wire::harness::{
    BareTools, Dialog, DialogKind, Group, LiveCall, LiveEnded, LiveSettled, LiveState, LiveTurn,
    Voice,
};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use super::{
    Acp, Answering, Asked, CANCELLED, CANCELLED_WITHIN, Host, LifecycleEvent, PendingAsks,
    open_or_stop, option_values, rejected, word,
};

/// How long a stop waits for the turn to end before it answers `no-answer`.
const STOP_WITHIN: Duration = Duration::from_millis(2500);
const STEER_CANCEL_WITHIN: Duration = Duration::from_millis(2000);
/// How long an autonomous wakeup inferred solely from ACP `session/update` (without hook
/// signals, e.g. on bare turns) stays active after its last update once no calls run.
const AUTONOMOUS_QUIET: Duration = Duration::from_secs(15);
/// Grace window after a hook `Stop(fullyIdle: true)` during which trailing stdout-buffered
/// chunks or usage frames from the just-ended wakeup do not open a spurious non-hook wakeup.
const POST_STOP_DRAIN: Duration = Duration::from_millis(500);

/// Keep the turn: open the conversation, be its copy behind the door until the runtime
/// signals the end; the error is the line for standard error.
pub async fn keep(host: &impl Host, asked: Asked) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", refusal::START_FAILED);
    let url = asked.door.clone().unwrap_or_default();
    let cwd = std::env::current_dir().map_err(failed)?;
    let mut terms = signal(SignalKind::terminate()).map_err(failed)?;
    let mut interrupts = signal(SignalKind::interrupt()).map_err(failed)?;
    let bare_mode = asked.bare.as_ref().map(|_| asked.bare_tools);
    let no_tools = bare_mode == Some(BareTools::None);
    let bare_system = (!host.native_bare_system() && asked.act == "new")
        .then(|| {
            asked
                .bare
                .as_ref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .filter(|s| !s.trim().is_empty())
        })
        .flatten();
    let mut acp = Acp::open(host, &asked, bare_mode)
        .await
        .map_err(failed)?;
    let (lifecycle_sock, _lifecycle_guard) = match acp.take_lifecycle() {
        Some(sock) => match sock.into_async() {
            Ok((async_sock, guard)) => (Some(async_sock), Some(guard)),
            Err(_) => (None, None),
        },
        None => (None, None),
    };
    let outcome = async {
        let (session, opened, _lock) =
            open_or_stop(host, &asked, &mut acp, &cwd, &mut terms, &mut interrupts).await?;
        let began = super::drive::now();
        if let Some(file) = std::env::var_os(door::COMPACT_VAR) {
            compacted(Path::new(&file), began);
        }
        let (out, outgoing) = mpsc::unbounded_channel();
        let (state, watched) = watch::channel(LiveState::default());
        let (told, mut heard) = mpsc::unbounded_channel();
        let live_welcomed = Arc::new(AtomicBool::new(false));
        let mut copy = Copy::new(
            host,
            session,
            if no_tools { None } else { asked.hook.clone() },
            bare_system,
            Arc::clone(&live_welcomed),
            lifecycle_sock.is_some(),
            &opened,
            began,
            out,
            state,
        );
        copy.publish();
        let hello = Hello {
            harness: host.harness().id().to_owned(),
            session: copy.session.clone(),
            cwd: cwd.clone(),
        };
        let linked = tokio::spawn(link(
            url,
            asked.steery_config.clone(),
            hello,
            watched,
            outgoing,
            told,
            Arc::clone(&live_welcomed),
        ));
        // The permissions that wait on the hook, indexed by Tokio task id.
        let mut asking = PendingAsks::default();
        let mut ending: Option<Instant> = None;
        let mut lifecycle_buf = [0u8; 4096];
        let result = loop {
            if ending.is_some() && copy.turn.is_none() && copy.autonomous.is_none() {
                break Ok(());
            }
            for request in std::mem::take(&mut acp.asks) {
                let Some(id) = request.get("id").cloned() else {
                    continue;
                };
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                let cancelled = copy.is_cancelled();
                match (&copy.hook, cancelled, no_tools) {
                    (_, _, true) => {
                        let rejection = json!({"outcome": rejected(params.get("options"))});
                        acp.answer(&id, rejection).await?;
                    }
                    (_, true, false) => acp.answer(&id, CANCELLED.clone()).await?,
                    (Some(hook), false, false) => {
                        let hook = hook.clone();
                        copy.open_dialog(id.clone(), &params);
                        asking.spawn(hook, id, params);
                    }
                    (None, false, false) => {
                        let rejection = json!({"outcome": rejected(params.get("options"))});
                        acp.answer(&id, rejection).await?;
                    }
                }
            }
            let stopping = copy.door.next_wait_deadline();
            let stops = async {
                match stopping {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let live_flush = async {
                match copy.live_flush_at() {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let autonomous_settle = async {
                match copy.autonomous_settle_at() {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let lifecycle_event = async {
                match &lifecycle_sock {
                    Some(sock) => sock.recv(&mut lifecycle_buf).await,
                    None => std::future::pending().await,
                }
            };
            let ended = async {
                match ending {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                message = acp.next() => {
                    if let Some(message) = message? {
                        let cancelled = copy.message(&mut acp, message).await?;
                        if cancelled {
                            asking.abandon(&mut acp).await?;
                            copy.clear_dialogs();
                        }
                    }
                }
                received = lifecycle_event => {
                    if let Ok(len) = received
                        && let Ok(event) = serde_json::from_slice::<LifecycleEvent>(&lifecycle_buf[..len])
                    {
                        copy.lifecycle(&mut acp, event).await;
                    }
                }
                Some((id, answer)) = asking.join_next() => {
                    copy.close_dialog(&id);
                    acp.answer(&id, answer).await?;
                }
                heard = heard.recv() => match heard {
                    Some(Heard::Ask(asked)) => {
                        if copy.ask(&mut acp, asked).await? {
                            asking.abandon(&mut acp).await?;
                            copy.clear_dialogs();
                        }
                    }
                    Some(Heard::Gone(why)) => {
                        break Err(format!("{}: the door closed: {why}", refusal::UNCLASSIFIED));
                    }
                    None => break Err(format!("{}: the door's link ended", refusal::UNCLASSIFIED)),
                },
                () = stops => copy.door.expire_waits(),
                () = live_flush => copy.flush_live(),
                () = autonomous_settle => copy.settle_autonomous(&mut acp).await,
                _ = terms.recv() => match ending {
                    Some(_) => break Ok(()),
                    None => {
                        ending = Some(Instant::now() + CANCELLED_WITHIN);
                        if copy.end(&mut acp).await? {
                            asking.abandon(&mut acp).await?;
                            copy.clear_dialogs();
                        }
                    }
                },
                _ = interrupts.recv() => match ending {
                    Some(_) => break Ok(()),
                    None => {
                        ending = Some(Instant::now() + CANCELLED_WITHIN);
                        if copy.end(&mut acp).await? {
                            asking.abandon(&mut acp).await?;
                            copy.clear_dialogs();
                        }
                    }
                },
                () = ended => break Ok(()),
            }
        };
        // Dropping the copy drops the link's input, which closes the door with 1000.
        drop(copy);
        let _ = tokio::time::timeout(DIAL_WITHIN, linked).await;
        result
    }
    .await;
    acp.close().await;
    outcome
}

/// Answer the `compact` ask in `file` as the door would, before any words go in: the
/// harness runs no compaction of Steery's, so the context starts where it did. The answer
/// frame goes to `compacted.json` beside the ask, 0600; an ask that does not read gets none.
fn compacted(file: &Path, began: u64) {
    let Some(asked) = std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return;
    };
    let Some(id) = asked.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let answer = match serde_json::from_value::<RuntimeFrame>(asked) {
        Ok(RuntimeFrame::Ask(Ask::Compact { .. })) => PluginFrame::Answer {
            id,
            ok: serde_json::to_value(DoorCompacted {
                from: began,
                forgot: 0,
            })
            .ok(),
            refused: None,
            error: None,
        },
        _ => PluginFrame::Answer {
            id,
            ok: None,
            refused: Some(refusal::UNCLASSIFIED.into()),
            error: Some("the ask is not a compact this copy reads".into()),
        },
    };
    let Some(dir) = file.parent() else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(&answer) else {
        return;
    };
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir.join(door::COMPACTED_FILE))
        .and_then(|mut written| written.write_all(&bytes));
}

/// The turn that runs: its prompt's id, when it began, the says whose words entered it,
/// and failure detection for harnesses that report refusal text with `end_turn`.
struct Turn {
    prompt: u64,
    began_at: u64,
    says: Vec<String>,
    /// The copy asked the harness to cancel it.
    cancelled: bool,
    answering: Answering,
    live_seq: u32,
    live: LiveStream,
}

/// An autonomous turn running inside the kept ACP process without a Steery-initiated
/// `session/prompt` in flight (for example, Antigravity waking on `<SYSTEM_MESSAGE>` from a
/// background shell task, daemon exit, timer, or sub-agent).
struct Autonomous {
    began_at: u64,
    /// True once a `PreInvocation` lifecycle hook confirmed this wakeup, so `Stop` settles it
    /// immediately; false when inferred from ACP `session/update` alone (settled after quiet).
    hook_driven: bool,
    last_activity: Instant,
    cancelled: bool,
    live_seq: u32,
    live: LiveStream,
}

#[derive(Clone, Copy)]
enum PickOption {
    Model,
    Thinking,
}

struct PendingPick {
    ask: String,
    option: PickOption,
    value: String,
    then_thinking: Option<String>,
    /// Thinking level active before a model-only switch, restored if the new model resets
    /// `thought_level` to a different default (such as `low`) while still supporting it.
    preserve_thinking: Option<String>,
}

/// The conversation's copy: what runs, what waits, and what the door was answered.
struct Copy<'h, H: Host> {
    host: &'h H,
    session: String,
    hook: Option<String>,
    /// Bare system prompt prepended once to the first prompt of a new bare session.
    pending_system: Option<String>,
    /// The models the harness offered when it opened the session; empty where it named none.
    models: Vec<String>,
    model: Option<String>,
    /// The thinking level and its offered values where the session exposes ACP `configOptions`.
    thinking: Option<String>,
    thinking_options: Vec<String>,
    config_options: bool,
    /// True when the harness opened the session with ACP metadata (`configOptions` or `models`)
    /// but no loaded model catalog; cleared once `configOptions` later delivers models.
    model_catalog_missing: bool,
    /// When the context starts.
    began: u64,
    turn: Option<Turn>,
    /// Autonomous wakeup running outside any active `session/prompt` request.
    autonomous: Option<Autonomous>,
    /// Non-daemon background tasks or sub-agents remain running after a `Stop(fullyIdle: false)`.
    background_waiting: bool,
    /// True once at least one prompt has been sent on this copy (distinguishes startup frames
    /// from post-prompt autonomous wakeups).
    ever_prompted: bool,
    /// True when the per-turn lifecycle hook socket is attached to this copy.
    lifecycle_attached: bool,
    /// Instant of the last `Stop(fullyIdle: true)` lifecycle hook, suppressing spurious wakeups
    /// from trailing stdout-buffered chunks of the just-ended turn.
    last_hook_stop: Option<Instant>,
    /// Picks that wait for the harness's answer, by the request id.
    picks: HashMap<u64, PendingPick>,
    /// Open ACP `session/request_permission` prompts awaiting a hook answer, oldest first.
    dialogs: Vec<(Value, Dialog)>,
    context_left: Option<f64>,
    door: KeptDoor,
}

impl<'h, H: Host> Copy<'h, H> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        host: &'h H,
        session: String,
        hook: Option<String>,
        pending_system: Option<String>,
        live_welcomed: Arc<AtomicBool>,
        lifecycle_attached: bool,
        opened: &Value,
        began: u64,
        out: mpsc::UnboundedSender<String>,
        state: watch::Sender<LiveState>,
    ) -> Self {
        let mut copy = Self {
            host,
            session,
            hook,
            pending_system,
            models: Vec::new(),
            model: None,
            thinking: None,
            thinking_options: Vec::new(),
            config_options: false,
            model_catalog_missing: super::missing_model_catalog(opened),
            began,
            turn: None,
            autonomous: None,
            background_waiting: false,
            ever_prompted: false,
            lifecycle_attached,
            last_hook_stop: None,
            picks: HashMap::new(),
            dialogs: Vec::new(),
            context_left: None,
            door: KeptDoor::new(live_welcomed, out, state),
        };
        if let Some(options) = opened.get("configOptions")
            && copy.apply_config_options(options)
        {
            copy.config_options = true;
        } else {
            copy.models = opened
                .pointer("/models/availableModels")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|model| model.get("modelId")?.as_str().map(str::to_owned))
                .collect();
            copy.model = opened
                .pointer("/models/currentModelId")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        copy
    }

    /// Refresh model, thinking level, and their offered values from ACP `configOptions`.
    /// Returns true when `options` carries a `model` config option.
    fn apply_config_options(&mut self, options: &Value) -> bool {
        let Some(model_opt) = config_option(options, "model") else {
            return false;
        };
        self.models = option_values(Some(model_opt));
        self.model = model_opt
            .get("currentValue")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if !self.models.is_empty() || self.model.as_deref().is_some_and(|m| !m.is_empty()) {
            self.model_catalog_missing = false;
        }
        if let Some(think_opt) = config_option(options, self.host.thinking()) {
            self.thinking_options = option_values(Some(think_opt));
            self.thinking = think_opt
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::to_owned);
        } else {
            self.thinking_options.clear();
            self.thinking = None;
        }
        true
    }

    /// Normalize a joined model name like `gemini-4-carbon-low` against known base models when
    /// the session uses ACP `configOptions`.
    fn normalize_pick(
        &self,
        model: Option<String>,
        thinking: Option<String>,
    ) -> (Option<String>, Option<String>) {
        let Some(named) = model else {
            return (None, thinking);
        };
        if !self.config_options || self.models.is_empty() || self.models.contains(&named) {
            return (Some(named), thinking);
        }
        let split = self
            .models
            .iter()
            .filter_map(|known| {
                let level = named.strip_prefix(known.as_str())?.strip_prefix('-')?;
                (!level.is_empty()).then(|| (known.clone(), level.to_owned()))
            })
            .max_by_key(|(known, _)| known.len());
        match split {
            Some((base, level)) => (Some(base), thinking.or(Some(level))),
            None => (Some(named), thinking),
        }
    }

    fn idle(&self) -> bool {
        self.turn.is_none()
            && self.autonomous.is_none()
            && !self.background_waiting
            && self.door.calls.is_empty()
            && self.door.held.is_empty()
    }

    fn is_cancelled(&self) -> bool {
        self.turn.as_ref().is_some_and(|turn| turn.cancelled)
            || self.autonomous.as_ref().is_some_and(|wake| wake.cancelled)
    }

    fn open_dialog(&mut self, id: Value, params: &Value) {
        let dialog = dialog_from_permission(params, super::drive::now());
        if !self.dialogs.iter().any(|(existing, _)| existing == &id) {
            self.dialogs.push((id, dialog));
            self.publish();
        }
    }

    fn close_dialog(&mut self, id: &Value) {
        let before = self.dialogs.len();
        self.dialogs.retain(|(existing, _)| existing != id);
        if self.dialogs.len() != before {
            self.publish();
        }
    }

    fn clear_dialogs(&mut self) {
        if !self.dialogs.is_empty() {
            self.dialogs.clear();
            self.publish();
        }
    }

    /// Send the state where it changed; the link sends it at most every `STATE_EVERY`.
    fn publish(&self) {
        let turn = self
            .turn
            .as_ref()
            .map(|turn| LiveTurn {
                began_at: turn.began_at,
                says: turn.says.clone(),
            })
            .or_else(|| {
                self.autonomous.as_ref().map(|wake| LiveTurn {
                    began_at: wake.began_at,
                    says: Vec::new(),
                })
            });
        let state = LiveState {
            turn,
            idle: Some(self.idle()),
            pending: (!self.door.held.is_empty()).then_some(true),
            typing: Some(false),
            jobs: u32::from(self.background_waiting),
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            context_left: self.context_left,
            calls: self.door.calls.clone(),
            ended: self.door.ended.iter().cloned().collect(),
            dialog: self.dialogs.first().map(|(_, dialog)| dialog.clone()),
            settled: self.door.settled.iter().cloned().collect(),
            ..LiveState::default()
        };
        self.door.publish(state);
    }

    /// Close the active live stream segment at a tool-call boundary (`LiveStop::ToolUse`) and
    /// open the next segment so thinking/text before and after tool calls stay separated.
    fn rotate_live_for_tool(&mut self, at: u64) {
        if !self.door.streams_live() {
            return;
        }
        let now = std::time::Instant::now();
        let frames = if let Some(turn) = self.turn.as_mut() {
            if turn.live.has_activity() {
                let ended = turn.live.finish_all(LiveStop::ToolUse, at, now);
                turn.live_seq = turn.live_seq.saturating_add(1);
                turn.live = LiveStream::new(format!("acp-{}-{}", turn.prompt, turn.live_seq));
                ended
            } else {
                Vec::new()
            }
        } else if let Some(wake) = self.autonomous.as_mut() {
            if wake.live.has_activity() {
                let ended = wake.live.finish_all(LiveStop::ToolUse, at, now);
                wake.live_seq = wake.live_seq.saturating_add(1);
                wake.live =
                    LiveStream::new(format!("acp-wake-{}-{}", wake.began_at, wake.live_seq));
                ended
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        self.door.send_frames(frames);
    }

    fn live_flush_at(&self) -> Option<Instant> {
        self.door
            .streams_live()
            .then(|| {
                self.turn
                    .as_ref()
                    .and_then(|turn| turn.live.next_flush_at())
                    .or_else(|| {
                        self.autonomous
                            .as_ref()
                            .and_then(|wake| wake.live.next_flush_at())
                    })
                    .map(Instant::from_std)
            })
            .flatten()
    }

    fn flush_live(&mut self) {
        if !self.door.streams_live() {
            return;
        }
        let now_ms = super::drive::now();
        let now = std::time::Instant::now();
        let frame = if let Some(turn) = self.turn.as_mut() {
            turn.live.flush(now_ms, now)
        } else if let Some(wake) = self.autonomous.as_mut() {
            wake.live.flush(now_ms, now)
        } else {
            None
        };
        if let Some(frame) = frame {
            self.door.send_frame(frame);
        }
    }

    /// When a non-hook autonomous wakeup (inferred solely from ACP `session/update`) settles
    /// once no calls remain in flight.
    fn autonomous_settle_at(&self) -> Option<Instant> {
        if self.turn.is_some() || self.background_waiting || !self.door.calls.is_empty() {
            return None;
        }
        let wake = self.autonomous.as_ref()?;
        (!wake.hook_driven).then(|| wake.last_activity + AUTONOMOUS_QUIET)
    }

    /// Finish an autonomous wakeup, resolve pending stops, and drain any held words.
    async fn finish_autonomous(&mut self, acp: &mut Acp, stop: LiveStop) {
        if let Some(mut wake) = self.autonomous.take()
            && self.door.streams_live()
        {
            self.door.send_frames(wake.live.finish_all(
                stop,
                super::drive::now(),
                std::time::Instant::now(),
            ));
        }
        self.door.calls.clear();
        self.dialogs.clear();
        self.door.resolve_stops(true);
        if self.door.parked || self.door.ending {
            self.door.drop_held();
        } else if !self.door.held.is_empty() {
            let _ = self.start_held(acp).await;
        }
        self.publish();
    }

    /// Settle a quiet non-hook autonomous wakeup.
    async fn settle_autonomous(&mut self, acp: &mut Acp) {
        if self.autonomous_settle_at().is_none() {
            return;
        }
        self.finish_autonomous(acp, LiveStop::Stop).await;
    }

    /// Apply one per-turn hook lifecycle event (`PreInvocation` or `Stop`).
    async fn lifecycle(&mut self, acp: &mut Acp, event: LifecycleEvent) {
        match event {
            LifecycleEvent::Invoked { session } => {
                if session != self.session {
                    return;
                }
                self.background_waiting = false;
                if self.turn.is_none() {
                    let now = Instant::now();
                    match self.autonomous.as_mut() {
                        Some(wake) => {
                            wake.hook_driven = true;
                            wake.last_activity = now;
                        }
                        None => {
                            let at = super::drive::now();
                            self.autonomous = Some(Autonomous {
                                began_at: at,
                                hook_driven: true,
                                last_activity: now,
                                cancelled: false,
                                live_seq: 0,
                                live: LiveStream::new(format!("acp-wake-{at}")),
                            });
                        }
                    }
                }
                self.publish();
            }
            LifecycleEvent::Stopped {
                session,
                fully_idle,
            } => {
                if session != self.session {
                    return;
                }
                if !fully_idle {
                    self.background_waiting = true;
                    if self.turn.is_none()
                        && let Some(mut wake) = self.autonomous.take()
                        && self.door.streams_live()
                    {
                        self.door.send_frames(wake.live.finish_all(
                            LiveStop::Stop,
                            super::drive::now(),
                            std::time::Instant::now(),
                        ));
                    }
                    self.publish();
                } else {
                    self.background_waiting = false;
                    self.last_hook_stop = Some(Instant::now());
                    if self.turn.is_none() {
                        let stop = if self.autonomous.as_ref().is_some_and(|w| w.cancelled) {
                            LiveStop::Aborted
                        } else {
                            LiveStop::Stop
                        };
                        self.finish_autonomous(acp, stop).await;
                    } else {
                        self.publish();
                    }
                }
            }
        }
    }

    /// Prompt the harness with the words of `says`, held or new, joined.
    async fn prompt(&mut self, acp: &mut Acp, says: Vec<(String, String)>) -> Result<(), String> {
        let joined = says
            .iter()
            .map(|(_, words)| words.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let words = match &self.pending_system {
            Some(system) => super::wrap_bare_system(system, &joined),
            None => joined,
        };
        let prompt = acp.prompt(&self.session, &words).await?;
        self.pending_system = None;
        let at = super::drive::now();
        let ids: Vec<String> = says.into_iter().map(|(id, _)| id).collect();
        self.door.mark_taken(&ids, at);
        if let Some(mut wake) = self.autonomous.take()
            && self.door.streams_live()
        {
            self.door.send_frames(wake.live.finish_all(
                LiveStop::Aborted,
                at,
                std::time::Instant::now(),
            ));
        }
        self.ever_prompted = true;
        self.background_waiting = false;
        self.turn = Some(Turn {
            prompt,
            began_at: at,
            says: ids,
            cancelled: false,
            answering: Answering::default(),
            live_seq: 0,
            live: LiveStream::new(format!("acp-{prompt}")),
        });
        self.door.parked = false;
        self.publish();
        Ok(())
    }

    async fn start_held(&mut self, acp: &mut Acp) -> Result<(), String> {
        let (held, ids) = self.door.take_held();
        if let Err(why) = self.prompt(acp, held).await {
            let word = super::door_refusal(&why);
            self.door.fail_says_with(&ids, word, &why);
            self.publish();
            return Err(why);
        }
        Ok(())
    }

    fn fail_cancel(&mut self, why: &str) {
        self.door.fail_cancel(why);
        self.publish();
    }

    /// Ask the harness to cancel the running turn or autonomous wakeup, once; true where it asked now.
    async fn cancel(&mut self, acp: &mut Acp) -> Result<bool, String> {
        if let Some(turn) = self.turn.as_mut().filter(|turn| !turn.cancelled) {
            turn.cancelled = true;
            if let Err(why) = acp.cancel(&self.session).await {
                self.fail_cancel(&why);
                return Err(why);
            }
            return Ok(true);
        }
        if let Some(wake) = self.autonomous.as_mut().filter(|wake| !wake.cancelled) {
            wake.cancelled = true;
            let hook_driven = wake.hook_driven;
            if let Err(why) = acp.cancel(&self.session).await {
                self.fail_cancel(&why);
                return Err(why);
            }
            if !hook_driven {
                self.background_waiting = false;
                self.finish_autonomous(acp, LiveStop::Aborted).await;
            }
            return Ok(true);
        }
        if self.background_waiting {
            self.background_waiting = false;
            if let Err(why) = acp.cancel(&self.session).await {
                self.fail_cancel(&why);
                return Err(why);
            }
            self.finish_autonomous(acp, LiveStop::Aborted).await;
            return Ok(true);
        }
        Ok(false)
    }

    /// The runtime ends the copy: from here on every ask is answered `ending`, held words are
    /// let go, and a running turn is cancelled; true where it was cancelled now.
    async fn end(&mut self, acp: &mut Acp) -> Result<bool, String> {
        self.door.ending = true;
        self.door.drop_held();
        self.publish();
        self.cancel(acp).await
    }

    /// One message of the harness: the answer to a prompt or a pick, or an update of the
    /// session; true where the copy cancelled the turn on it.
    async fn message(&mut self, acp: &mut Acp, message: Value) -> Result<bool, String> {
        let id = message.get("id").and_then(Value::as_u64);
        if let Some(id) = id
            && self.turn.as_ref().is_some_and(|turn| turn.prompt == id)
        {
            self.turn_ended(acp, &message).await;
            return Ok(false);
        }
        if let Some(pending) = id.and_then(|id| self.picks.remove(&id)) {
            if let Some(error) = message.get("error") {
                self.door.reply(&pending.ask, Err((word(error), said(error))));
                return Ok(false);
            }
            let returned_options = message.pointer("/result/configOptions");
            if let Some(options) = returned_options {
                self.apply_config_options(options);
            } else {
                match pending.option {
                    PickOption::Model => self.model = Some(pending.value.clone()),
                    PickOption::Thinking => self.thinking = Some(pending.value.clone()),
                }
            }
            if returned_options.is_some() {
                let label = self.host.harness().label();
                match pending.option {
                    PickOption::Model => {
                        if let Some(actual) = self.model.as_deref()
                            && actual != pending.value.as_str()
                        {
                            let line = format!(
                                "{label} kept model at {actual} instead of {}",
                                pending.value
                            );
                            self.publish();
                            self.door
                                .reply(&pending.ask, Err((refusal::MODEL_MISSING, line)));
                            return Ok(false);
                        }
                    }
                    PickOption::Thinking => {
                        if let Some(actual) = self.thinking.as_deref()
                            && actual != pending.value.as_str()
                        {
                            let line = format!(
                                "{label} kept {} at {actual} instead of {}",
                                self.host.thinking(),
                                pending.value
                            );
                            self.publish();
                            self.door
                                .reply(&pending.ask, Err((refusal::SELECTION_UNSUPPORTED, line)));
                            return Ok(false);
                        }
                    }
                }
            }
            if let Some(level) = pending.then_thinking {
                if self.thinking_options.is_empty() || !self.thinking_options.contains(&level) {
                    let label = self.host.harness().label();
                    let model = self.model.as_deref().unwrap_or("this model");
                    let line = format!("{label}'s {model} has no thinking level {level}");
                    self.publish();
                    self.door
                        .reply(&pending.ask, Err((refusal::SELECTION_UNSUPPORTED, line)));
                    return Ok(false);
                }
                let (method, params) = self.host.pick(&self.session, self.host.thinking(), &level);
                let request = match acp.request(method, params).await {
                    Ok(request) => request,
                    Err(why) => {
                        self.door
                            .reply(&pending.ask, Err((refusal::UNAVAILABLE, why.clone())));
                        return Err(why);
                    }
                };
                self.picks.insert(
                    request,
                    PendingPick {
                        ask: pending.ask,
                        option: PickOption::Thinking,
                        value: level,
                        then_thinking: None,
                        preserve_thinking: None,
                    },
                );
                return Ok(false);
            }
            if matches!(pending.option, PickOption::Model)
                && let Some(prev) = pending.preserve_thinking
                && self.thinking.as_deref() != Some(prev.as_str())
                && self.thinking_options.contains(&prev)
            {
                let (method, params) = self.host.pick(&self.session, self.host.thinking(), &prev);
                let request = match acp.request(method, params).await {
                    Ok(request) => request,
                    Err(why) => {
                        self.door
                            .reply(&pending.ask, Err((refusal::UNAVAILABLE, why.clone())));
                        return Err(why);
                    }
                };
                self.picks.insert(
                    request,
                    PendingPick {
                        ask: pending.ask,
                        option: PickOption::Thinking,
                        value: prev,
                        then_thinking: None,
                        preserve_thinking: None,
                    },
                );
                return Ok(false);
            }
            self.publish();
            self.door.reply(
                &pending.ask,
                Ok(picked_value(self.model.clone(), self.thinking.clone())),
            );
            return Ok(false);
        }
        if message.get("method").and_then(Value::as_str) == Some("session/update")
            && message.pointer("/params/sessionId").and_then(Value::as_str)
                == Some(self.session.as_str())
            && let Some(update) = message.pointer("/params/update")
        {
            self.update(update);
        }
        Ok(false)
    }

    /// The harness answered the running turn's prompt: the turn settled. Held words go in
    /// as the next prompt, unless the person paused the conversation or it ends.
    async fn turn_ended(&mut self, acp: &mut Acp, answer: &Value) {
        let Some(mut turn) = self.turn.take() else {
            return;
        };
        let label = self.host.harness().label();
        let (failed, error, stop) = if turn.cancelled {
            (false, None, LiveStop::Aborted)
        } else {
            match (answer.get("error"), answer.pointer("/result/stopReason")) {
                (Some(error), _) => (true, Some(said(error)), LiveStop::Error),
                (None, Some(Value::String(reason))) if reason == "end_turn" => {
                    match turn.answering.failure() {
                        Some(line) => (true, Some(line.to_owned()), LiveStop::Error),
                        None => (false, None, LiveStop::Stop),
                    }
                }
                (None, Some(Value::String(reason))) if reason == "max_tokens" => {
                    (false, None, LiveStop::Length)
                }
                (None, Some(Value::String(reason))) if reason == "cancelled" => {
                    (false, None, LiveStop::Aborted)
                }
                (None, reason) => (
                    true,
                    Some(format!(
                        "{label} stopped the turn: {}",
                        reason.and_then(Value::as_str).unwrap_or("no reason")
                    )),
                    LiveStop::Error,
                ),
            }
        };
        let now_ms = super::drive::now();
        if self.door.streams_live() {
            self.door.send_frames(turn.live.finish_all(
                stop,
                now_ms,
                std::time::Instant::now(),
            ));
        }
        self.door.push_settled(LiveSettled {
            began_at: turn.began_at,
            at: now_ms,
            says: turn.says,
            failed,
            error,
        });
        if matches!(stop, LiveStop::Aborted) {
            self.background_waiting = false;
        }
        self.door.calls.clear();
        self.dialogs.clear();
        self.door.resolve_stops(true);
        if self.door.parked || self.door.ending {
            self.door.drop_held();
        } else if !self.door.held.is_empty() {
            let _ = self.start_held(acp).await;
        }
        self.publish();
    }

    /// A `session/update` of the session: live text chunks, the calls that run and end,
    /// failure text, and context left. Updates arriving with no active `session/prompt`
    /// (for example, Antigravity waking on `<SYSTEM_MESSAGE>` after a prompt already ended)
    /// open or refresh an autonomous wakeup so `execution=running` stays accurate.
    fn update(&mut self, update: &Value) {
        let text = |key: &str| update.get(key).and_then(Value::as_str);
        let kind = text("sessionUpdate");
        let mut publish = false;
        if self.turn.is_none() {
            let status = text("status");
            let post_stop_drain = self.lifecycle_attached
                && self
                    .last_hook_stop
                    .is_some_and(|at| at.elapsed() < POST_STOP_DRAIN);
            let wakes = match kind {
                Some("tool_call") => matches!(status, Some("pending" | "in_progress")),
                Some("tool_call_update") => {
                    matches!(status, Some("pending" | "in_progress"))
                        || (self.ever_prompted
                            && !post_stop_drain
                            && matches!(status, Some("completed" | "failed")))
                }
                Some("agent_message_chunk" | "agent_thought_chunk" | "plan") => !post_stop_drain,
                Some("usage_update") => {
                    self.ever_prompted
                        && !post_stop_drain
                        && update
                            .get("used")
                            .and_then(Value::as_f64)
                            .is_some_and(|used| used > 0.0)
                }
                _ => false,
            };
            if wakes {
                let now = Instant::now();
                match self.autonomous.as_mut() {
                    Some(wake) => wake.last_activity = now,
                    None => {
                        let at = super::drive::now();
                        self.autonomous = Some(Autonomous {
                            began_at: at,
                            hook_driven: false,
                            last_activity: now,
                            cancelled: false,
                            live_seq: 0,
                            live: LiveStream::new(format!("acp-wake-{at}")),
                        });
                        publish = true;
                    }
                }
            }
        }
        let streams = self.door.streams_live();
        let mut live_frame = None;
        let voice = match kind {
            Some("agent_message_chunk") => Some(Voice::Agent),
            Some("agent_thought_chunk") => Some(Voice::Thought),
            _ => None,
        };
        if let Some(turn) = self.turn.as_mut() {
            turn.answering.hear(self.host, update);
            if streams
                && let Some(voice) = voice
                && let Some(delta) = update.pointer("/content/text").and_then(Value::as_str)
            {
                live_frame = turn.live.push(
                    voice,
                    delta,
                    super::drive::now(),
                    std::time::Instant::now(),
                );
            }
        } else if let Some(wake) = self.autonomous.as_mut()
            && streams
            && let Some(voice) = voice
            && let Some(delta) = update.pointer("/content/text").and_then(Value::as_str)
        {
            live_frame = wake.live.push(
                voice,
                delta,
                super::drive::now(),
                std::time::Instant::now(),
            );
        }
        if let Some(frame) = live_frame {
            self.door.send_frame(frame);
        }
        match kind {
            Some("tool_call" | "tool_call_update") => {
                let Some(id) = text("toolCallId") else {
                    if publish {
                        self.publish();
                    }
                    return;
                };
                let running = self.door.calls.iter().position(|call| call.id == id);
                let now_ms = super::drive::now();
                let raw_input = update.get("rawInput").unwrap_or(&Value::Null);
                let title = text("title");
                let acp_kind = text("kind");
                match (text("status"), running) {
                    (Some("completed" | "failed"), Some(at)) => {
                        self.door.calls.remove(at);
                        self.door.push_ended(LiveEnded {
                            id: id.to_owned(),
                            at: now_ms,
                        });
                        publish = true;
                    }
                    (Some("pending" | "in_progress"), None) => {
                        self.rotate_live_for_tool(now_ms);
                        let tool = self.host.tool(id, update);
                        let (group, server) = acp_call_group(acp_kind, &tool, raw_input);
                        let detail = acp_call_detail(&tool, update);
                        let about =
                            live_call::extract_about(&tool, raw_input, title, detail.as_deref());
                        let output = acp_call_output(update);
                        let output_at = output.as_ref().map(|_| now_ms);
                        self.door.calls.push(LiveCall {
                            id: id.to_owned(),
                            tool,
                            since: now_ms,
                            group,
                            server,
                            detail,
                            about,
                            output,
                            output_at,
                            children: Vec::new(),
                            jobs: Vec::new(),
                        });
                        publish = true;
                    }
                    (Some("pending" | "in_progress") | None, Some(at)) => {
                        let refined = self.host.tool(id, update);
                        let call = &mut self.door.calls[at];
                        if refined != "other" && call.tool != refined {
                            call.tool = refined;
                            publish = true;
                        }
                        let (group, server) = acp_call_group(acp_kind, &call.tool, raw_input);
                        if group.is_some() && call.group != group {
                            call.group = group;
                            publish = true;
                        }
                        if server.is_some() && call.server != server {
                            call.server = server;
                            publish = true;
                        }
                        if let Some(detail) = acp_call_detail(&call.tool, update)
                            && call.detail.as_deref() != Some(detail.as_str())
                        {
                            call.detail = Some(detail);
                            publish = true;
                        }
                        if let Some(about) = live_call::extract_about(
                            &call.tool,
                            raw_input,
                            title,
                            call.detail.as_deref(),
                        ) && call.about.as_deref() != Some(about.as_str())
                        {
                            call.about = Some(about);
                            publish = true;
                        }
                        if let Some(output) = acp_call_output(update)
                            && call.output.as_deref() != Some(output.as_str())
                        {
                            call.output = Some(output);
                            call.output_at = Some(now_ms);
                            publish = true;
                        }
                    }
                    _ => {}
                }
            }
            Some("usage_update") => {
                let used = update.get("used").and_then(Value::as_f64);
                let size = update.get("size").and_then(Value::as_f64);
                if let (Some(used), Some(size)) = (used, size.filter(|size| *size > 0.0)) {
                    self.context_left = Some((1.0 - used / size).clamp(0.0, 1.0));
                    publish = true;
                }
            }
            _ => {}
        }
        if publish {
            self.publish();
        }
    }

    /// One ask of the runtime; true where the copy cancelled the turn on it.
    async fn ask(&mut self, acp: &mut Acp, ask: Ask) -> Result<bool, String> {
        let id = ask_id(&ask).to_owned();
        if self.door.replay_cached(&ask) || self.door.check_ending(&id) {
            return Ok(false);
        }
        let label = self.host.harness().label();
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
                    label,
                    throw.as_deref(),
                ) == SayCheck::Handled
                {
                    return Ok(false);
                }
                if self.turn.is_none() && self.autonomous.is_none() {
                    match self.prompt(acp, vec![(id.clone(), words)]).await {
                        Ok(()) => {
                            if let Some(Said::Taken(queued, taken)) =
                                self.door.said.get(&id).cloned()
                            {
                                self.door.reply(&id, Ok(taken_value(queued, taken)));
                            }
                        }
                        Err(why) => {
                            let word = super::door_refusal(&why);
                            self.door
                                .fail_says_with(std::slice::from_ref(&id), word, &why);
                            self.door.reply(&id, Err((word, why)));
                            self.publish();
                        }
                    }
                } else if mode == DoorSayMode::Steer {
                    // Force-steer immediately: cancel whatever turn or tool runs and feed
                    // the words as soon as the harness settles (measured ~16 ms on agy acp).
                    self.door.hold_steer(
                        id,
                        words,
                        super::drive::now(),
                        Some(Instant::now() + STEER_CANCEL_WITHIN),
                    );
                    let cancelled = self.cancel(acp).await?;
                    self.publish();
                    return Ok(cancelled);
                } else {
                    self.door.queue_say(id, words, super::drive::now());
                    self.publish();
                }
                Ok(false)
            }
            Ask::Pick {
                model, thinking, ..
            } => {
                let (model, thinking) = self.normalize_pick(model, thinking);
                if (model.is_some() || thinking.is_some()) && self.model_catalog_missing {
                    let line = format!("{label} opened the session without a model catalog");
                    self.door.reply(&id, Err((refusal::UNAVAILABLE, line)));
                    return Ok(false);
                }
                if thinking.is_some() && !self.config_options {
                    let line = format!("{label} takes no thinking level from its ACP client");
                    self.door
                        .reply(&id, Err((refusal::SELECTION_UNSUPPORTED, line)));
                    return Ok(false);
                }
                match (model, thinking) {
                    (None, None) => {
                        self.door.reply(
                            &id,
                            Ok(picked_value(self.model.clone(), self.thinking.clone())),
                        );
                        Ok(false)
                    }
                    (Some(model), thinking) => {
                        if !self.models.is_empty() && !self.models.contains(&model) {
                            let line = format!("{label} offers no model {model} here");
                            self.door.reply(&id, Err((refusal::MODEL_MISSING, line)));
                            return Ok(false);
                        }
                        let preserve_thinking =
                            thinking.is_none().then(|| self.thinking.clone()).flatten();
                        let (method, params) = self.host.pick(&self.session, "model", &model);
                        let request = match acp.request(method, params).await {
                            Ok(request) => request,
                            Err(why) => {
                                self.door.reply(&id, Err((refusal::UNAVAILABLE, why.clone())));
                                return Err(why);
                            }
                        };
                        self.picks.insert(
                            request,
                            PendingPick {
                                ask: id,
                                option: PickOption::Model,
                                value: model,
                                then_thinking: thinking,
                                preserve_thinking,
                            },
                        );
                        Ok(false)
                    }
                    (None, Some(level)) => {
                        if self.thinking_options.is_empty()
                            || !self.thinking_options.contains(&level)
                        {
                            let model = self.model.as_deref().unwrap_or("this model");
                            let line = format!("{label}'s {model} has no thinking level {level}");
                            self.door
                                .reply(&id, Err((refusal::SELECTION_UNSUPPORTED, line)));
                            return Ok(false);
                        }
                        let (method, params) =
                            self.host.pick(&self.session, self.host.thinking(), &level);
                        let request = match acp.request(method, params).await {
                            Ok(request) => request,
                            Err(why) => {
                                self.door.reply(&id, Err((refusal::UNAVAILABLE, why.clone())));
                                return Err(why);
                            }
                        };
                        self.picks.insert(
                            request,
                            PendingPick {
                                ask: id,
                                option: PickOption::Thinking,
                                value: level,
                                then_thinking: None,
                                preserve_thinking: None,
                            },
                        );
                        Ok(false)
                    }
                }
            }
            Ask::Stop { say, .. } => {
                if let Some(turn) = &self.turn {
                    if let Some(say) = &say
                        && !turn.says.iter().any(|began| began == self.door.say(say))
                    {
                        let line = "the running turn is not one that the say began".to_owned();
                        self.door.reply(&id, Err((refusal::OTHER_TURN, line)));
                        return Ok(false);
                    }
                    if say.is_none() {
                        self.door.parked = true;
                    }
                    self.door.stops.push((id, Instant::now() + STOP_WITHIN));
                    return self.cancel(acp).await;
                }
                if self.autonomous.is_some() || self.background_waiting {
                    if say.is_some() {
                        let line = "the running turn is not one that the say began".to_owned();
                        self.door.reply(&id, Err((refusal::OTHER_TURN, line)));
                        return Ok(false);
                    }
                    self.door.parked = true;
                    self.door.stops.push((id, Instant::now() + STOP_WITHIN));
                    return self.cancel(acp).await;
                }
                self.door.reply(&id, Ok(stopped_value(false)));
                Ok(false)
            }
            Ask::Force { say, .. } => {
                if !self.door.promote_forced(&id, &say) {
                    return Ok(false);
                }
                if self.turn.is_none() && self.autonomous.is_none() {
                    if let Err(why) = self.start_held(acp).await {
                        let word = super::door_refusal(&why);
                        self.door.reply(&id, Err((word, why)));
                        return Ok(false);
                    }
                    self.door.reply(&id, Ok(stopped_value(false)));
                    return Ok(false);
                }
                self.door.stops.push((id, Instant::now() + STOP_WITHIN));
                self.cancel(acp).await
            }
            Ask::Compact { .. } => {
                let answer = match self.turn {
                    Some(_) => Err((
                        steery_driver_common::door::HARNESS_BUSY,
                        format!("{label} runs a turn of the conversation"),
                    )),
                    None => Ok(compacted_value(self.began)),
                };
                self.door.reply(&id, answer);
                Ok(false)
            }
        }
    }
}

/// The harness's own line of a JSON-RPC error.
fn said(error: &Value) -> String {
    error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("refused")
        .to_owned()
}

fn config_option<'a>(options: &'a Value, id: &str) -> Option<&'a Value> {
    options
        .as_array()?
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
}

fn acp_call_group(
    acp_kind: Option<&str>,
    tool: &str,
    raw_input: &Value,
) -> (Option<Group>, Option<String>) {
    if let Some(server) = raw_input
        .get("ServerName")
        .or_else(|| raw_input.get("server"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if server == "steery" {
            return (Some(Group::Steery), None);
        }
        return (Some(Group::Mcp), Some(server.to_owned()));
    }
    let classified = live_call::classify_tool(tool);
    if classified.0.is_some() {
        return classified;
    }
    let group = match acp_kind {
        Some("execute") => Some(Group::Shell),
        Some("read") => Some(Group::FilesRead),
        Some("edit" | "delete" | "move") => Some(Group::FilesEdit),
        Some("search") => Some(Group::Search),
        Some("fetch") => Some(Group::Web),
        Some("think") => Some(Group::Plan),
        _ => None,
    };
    (group, None)
}

fn acp_call_detail(tool: &str, update: &Value) -> Option<String> {
    if let Some(raw_input) = update.get("rawInput")
        && let Some(detail) = live_call::extract_detail(tool, raw_input)
    {
        return Some(detail);
    }
    if let Some(locations) = update.get("locations").and_then(Value::as_array) {
        for loc in locations {
            if let Some(path) = loc.get("path").and_then(Value::as_str)
                && !path.trim().is_empty()
            {
                let line = loc.get("line").and_then(Value::as_u64);
                let text = match line {
                    Some(n) => format!("{path}:{n}"),
                    None => path.to_owned(),
                };
                return Some(live_call::cap_chars(&text, live_call::DETAIL_MAX));
            }
        }
    }
    None
}

fn acp_call_output(update: &Value) -> Option<String> {
    let blocks = update.get("content").and_then(Value::as_array)?;
    let mut parts = Vec::new();
    for block in blocks {
        if let Some(text) = block
            .pointer("/content/text")
            .or_else(|| block.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            parts.push(text.to_owned());
        } else if block.get("type").and_then(Value::as_str) == Some("diff")
            && let Some(path) = block.get("path").and_then(Value::as_str)
        {
            parts.push(format!("edited {path}"));
        }
    }
    if parts.is_empty() {
        return None;
    }
    live_call::bound_output_tail(&parts.join("\n"))
}

/// Build a structured [`Dialog`] from an ACP `session/request_permission` payload.
fn dialog_from_permission(params: &Value, since: u64) -> Dialog {
    let tool = params
        .pointer("/toolCall/title")
        .or_else(|| params.pointer("/toolCall/kind"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let title = match tool {
        Some(name) => live_call::cap_chars(&format!("Allow {name}?"), 80),
        None => "Permission needed".to_owned(),
    };
    Dialog {
        kind: DialogKind::Confirm,
        title,
        since,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::Told;

    struct TestHost;
    impl Host for TestHost {
        fn harness(&self) -> crate::Harness {
            crate::Harness::Gemini
        }
        fn told(&self) -> Told {
            Told::After
        }
    }

    #[test]
    fn open_and_close_permission_dialogs_publish_live_state_dialog() {
        let (out, _outgoing) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(LiveState::default());
        let host = TestHost;
        let mut copy = Copy::new(
            &host,
            "ses-1".into(),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            false,
            &json!({}),
            1_000,
            out,
            state_tx,
        );
        copy.open_dialog(
            json!(7),
            &json!({"toolCall": {"title": "run_shell_command"}}),
        );
        let opened = state_rx.borrow().clone();
        let dialog = opened.dialog.expect("permission request opens LiveState.dialog");
        assert_eq!(dialog.kind, DialogKind::Confirm);
        assert_eq!(dialog.title, "Allow run_shell_command?");

        copy.close_dialog(&json!(7));
        assert!(state_rx.borrow().dialog.is_none());

        copy.open_dialog(json!(8), &json!({}));
        assert_eq!(
            state_rx.borrow().dialog.as_ref().map(|d| d.title.as_str()),
            Some("Permission needed")
        );
        copy.clear_dialogs();
        assert!(state_rx.borrow().dialog.is_none());
    }

    #[tokio::test]
    async fn panicked_and_aborted_permission_tasks_clear_copy_dialogs_without_leak() {
        let (out, _outgoing) = mpsc::unbounded_channel();
        let (state_tx, state_rx) = watch::channel(LiveState::default());
        let host = TestHost;
        let mut copy = Copy::new(
            &host,
            "ses-join-err".into(),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            false,
            &json!({}),
            1_000,
            out,
            state_tx,
        );
        let mut asking = PendingAsks::default();

        // Spawn two concurrent permission tasks: one panics, one stays pending until aborted.
        let params_panic = json!({
            "toolCall": {"title": "run_shell_command"},
            "options": [{"optionId": "reject-once", "kind": "reject_once"}]
        });
        let params_abort = json!({
            "toolCall": {"title": "write_file"}
        });
        copy.open_dialog(json!(101), &params_panic);
        asking.spawn_task(json!(101), &params_panic, async {
            panic!("simulated permission hook panic");
        });
        copy.open_dialog(json!(102), &params_abort);
        let abort_handle = asking.spawn_task(json!(102), &params_abort, async {
            std::future::pending::<(Value, Value)>().await
        });

        // Panicked task resolves with its exact id and fail-closed rejection, clearing only its dialog.
        let (id1, answer1) = asking.join_next().await.expect("panicked task yields cleanup");
        assert_eq!(id1, json!(101));
        assert_eq!(answer1["outcome"]["optionId"], "reject-once");
        copy.close_dialog(&id1);
        assert_eq!(
            state_rx.borrow().dialog.as_ref().map(|d| d.title.as_str()),
            Some("Allow write_file?"),
            "sibling dialog remains open while panicked task dialog closes"
        );

        // Aborted task resolves with its exact id and cancelled outcome, clearing the last dialog.
        abort_handle.abort();
        let (id2, answer2) = asking.join_next().await.expect("aborted task yields cleanup");
        assert_eq!(id2, json!(102));
        assert_eq!(answer2["outcome"]["outcome"], "cancelled");
        copy.close_dialog(&id2);
        assert!(
            state_rx.borrow().dialog.is_none(),
            "aborted permission task must clear copy.dialogs"
        );
    }

    #[tokio::test]
    async fn model_pick_preserves_thinking_level_and_refuses_silent_clamp() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-door-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-acp-door");
        // Model switch resets thought_level to `low` in its response; subsequent set_config_option
        // restores `xhigh`, while setting `max` is silently clamped to `low`.
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":1}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"model-b\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-b\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"}]},{\"id\":\"thought_level\",\"currentValue\":\"low\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"},{\"value\":\"xhigh\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"xhigh\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-b\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"}]},{\"id\":\"thought_level\",\"currentValue\":\"xhigh\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"},{\"value\":\"xhigh\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"high\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-b\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"}]},{\"id\":\"thought_level\",\"currentValue\":\"low\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"},{\"value\":\"xhigh\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct AgyTestHost;
        impl Host for AgyTestHost {
            fn harness(&self) -> crate::Harness {
                crate::Harness::Antigravity
            }
            fn told(&self) -> Told {
                Told::Prompt
            }
            fn thinking(&self) -> &'static str {
                "thought_level"
            }
        }

        let host = AgyTestHost;
        let asked = Asked {
            binary: script,
            act: "new".into(),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked, None).await.unwrap();
        let opened = json!({
            "configOptions": [
                {"id": "model", "currentValue": "model-a", "options": [{"value": "model-a"}, {"value": "model-b"}]},
                {"id": "thought_level", "currentValue": "xhigh", "options": [{"value": "low"}, {"value": "high"}, {"value": "xhigh"}]}
            ]
        });
        let (out, mut outgoing) = mpsc::unbounded_channel();
        let (state_tx, _state_rx) = watch::channel(LiveState::default());
        let mut copy = Copy::new(
            &host,
            "ses-1".into(),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            false,
            &opened,
            1_000,
            out,
            state_tx,
        );

        // 1. Switch model with thinking=None: ACP resets thought_level to low, door restores xhigh.
        copy.ask(
            &mut acp,
            Ask::Pick {
                id: "p1".into(),
                model: Some("model-b".into()),
                thinking: None,
            },
        )
        .await
        .unwrap();
        let msg1 = acp.next().await.unwrap().unwrap();
        copy.message(&mut acp, msg1).await.unwrap();
        let msg2 = acp.next().await.unwrap().unwrap();
        copy.message(&mut acp, msg2).await.unwrap();
        let reply1: PluginFrame = serde_json::from_str(&outgoing.recv().await.unwrap()).unwrap();
        match reply1 {
            PluginFrame::Answer { id, ok: Some(ok), .. } => {
                assert_eq!(id, "p1");
                assert_eq!(ok["model"], "model-b");
                assert_eq!(ok["thinking"], "xhigh");
            }
            other => panic!("expected restored xhigh answer, got {other:?}"),
        }

        // 2. Ask for `high` when fake ACP silently clamps back to `low`: door refuses.
        copy.ask(
            &mut acp,
            Ask::Pick {
                id: "p2".into(),
                model: None,
                thinking: Some("high".into()),
            },
        )
        .await
        .unwrap();
        let msg3 = acp.next().await.unwrap().unwrap();
        copy.message(&mut acp, msg3).await.unwrap();
        let reply2: PluginFrame = serde_json::from_str(&outgoing.recv().await.unwrap()).unwrap();
        match reply2 {
            PluginFrame::Answer {
                id,
                refused: Some(word),
                ..
            } => {
                assert_eq!(id, "p2");
                assert_eq!(word, refusal::SELECTION_UNSUPPORTED);
            }
            other => panic!("expected refusal on silent clamp, got {other:?}"),
        }

        acp.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn force_during_autonomous_wakeup_cancels_instead_of_prompting_on_prompt_host() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-door-force-auto-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("methods.log");
        let script = dir.join("fake-acp-force-auto");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 while IFS= read -r line; do\n\
                   id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
                   method=$(printf '%s' \"$line\" | sed -n 's/.*\"method\":\"\\([^\"]*\\)\".*/\\1/p')\n\
                   printf '%s\\n' \"$method\" >> {log:?}\n\
                   case \"$method\" in\n\
                     initialize)\n\
                       printf '{{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{{\"protocolVersion\":1}}}}\\n' \"$id\"\n\
                       ;;\n\
                   esac\n\
                 done\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct PromptHost;
        impl Host for PromptHost {
            fn harness(&self) -> crate::Harness {
                crate::Harness::Antigravity
            }
            fn told(&self) -> Told {
                Told::Prompt
            }
        }

        let host = PromptHost;
        let asked = Asked {
            binary: script,
            act: "new".into(),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked, None).await.unwrap();
        let (out, _outgoing) = mpsc::unbounded_channel();
        let (state_tx, _state_rx) = watch::channel(LiveState::default());
        let mut copy = Copy::new(
            &host,
            "ses-auto".into(),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            false,
            &json!({}),
            1_000,
            out,
            state_tx,
        );
        // Simulate an active autonomous wakeup with a queued say waiting.
        copy.autonomous = Some(Autonomous {
            began_at: 1_500,
            hook_driven: true,
            last_activity: Instant::now(),
            cancelled: false,
            live_seq: 0,
            live: LiveStream::new("acp-wake-1500"),
        });
        copy.door.held.push(("s1".into(), "override".into()));
        copy.door.said.insert("s1".into(), Said::Held(1_600));

        let cancelled = copy
            .ask(
                &mut acp,
                Ask::Force {
                    id: "f1".into(),
                    say: "s1".into(),
                },
            )
            .await
            .unwrap();
        assert!(cancelled, "Ask::Force during autonomous wakeup must cancel");
        assert!(copy.turn.is_none(), "must not start a concurrent prompt while autonomous runs");
        assert_eq!(copy.door.held.len(), 1, "held say waits for autonomous cancel to settle");
        acp.close().await;

        let methods = std::fs::read_to_string(&log).unwrap();
        assert!(methods.lines().any(|m| m == "session/cancel"), "expected session/cancel: {methods}");
        assert!(!methods.lines().any(|m| m == "session/prompt"), "must not send concurrent session/prompt: {methods}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prompt_failures_reply_start_failed_without_crashing_copy() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-door-prompt-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-acp-prompt-fail");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":1}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = TestHost;
        let asked = Asked {
            binary: script,
            act: "new".into(),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked, None).await.unwrap();
        // Close stdin deterministically so every acp.prompt() write fails cleanly.
        acp.stdin = None;

        let (out, mut outgoing) = mpsc::unbounded_channel();
        let (state_tx, _state_rx) = watch::channel(LiveState::default());
        let mut copy = Copy::new(
            &host,
            "ses-fail".into(),
            None,
            Some("bare system prompt".into()),
            Arc::new(AtomicBool::new(false)),
            false,
            &json!({}),
            1_000,
            out,
            state_tx,
        );

        let next_answer = |outgoing: &mut mpsc::UnboundedReceiver<String>| -> (String, Option<String>) {
            let text = outgoing.try_recv().expect("expected answer frame");
            match serde_json::from_str::<PluginFrame>(&text).unwrap() {
                PluginFrame::Answer { id, refused, .. } => (id, refused),
                other => panic!("expected Answer frame, got {other:?}"),
            }
        };

        // 1. Ask::Say idle site catches prompt error, replies START_FAILED, preserves bare system prompt.
        let cancelled = copy
            .ask(
                &mut acp,
                Ask::Say {
                    id: "say-idle".into(),
                    words: "hello".into(),
                    mode: DoorSayMode::Queue,
                    idle: false,
                    throw: Some("t1".into()),
                },
            )
            .await
            .expect("idle Ask::Say prompt error must not crash keep()");
        assert!(!cancelled);
        assert_eq!(
            next_answer(&mut outgoing),
            ("say-idle".into(), Some(refusal::START_FAILED.into()))
        );
        assert_eq!(
            copy.pending_system.as_deref(),
            Some("bare system prompt"),
            "failed prompt must not lose bare system prompt"
        );
        // Empty-word poll of the failed say returns START_FAILED.
        copy.ask(
            &mut acp,
            Ask::Say {
                id: "say-idle".into(),
                words: String::new(),
                mode: DoorSayMode::Queue,
                idle: false,
                throw: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            next_answer(&mut outgoing),
            ("say-idle".into(), Some(refusal::START_FAILED.into()))
        );

        // 2. Ask::Force idle site catches start_held error and replies START_FAILED to both force & owed say.
        copy.door.held.push(("say-force".into(), "force me".into()));
        copy.door.said.insert("say-force".into(), Said::Held(1_100));
        copy.door.owed.push(("say-force-ask".into(), "say-force".into()));
        let cancelled = copy
            .ask(
                &mut acp,
                Ask::Force {
                    id: "force-idle".into(),
                    say: "say-force".into(),
                },
            )
            .await
            .expect("idle Ask::Force prompt error must not crash keep()");
        assert!(!cancelled);
        assert_eq!(
            next_answer(&mut outgoing),
            ("say-force-ask".into(), Some(refusal::START_FAILED.into()))
        );
        assert_eq!(
            next_answer(&mut outgoing),
            ("force-idle".into(), Some(refusal::START_FAILED.into()))
        );

        // 3. turn_ended() draining held words catches start_held error without crashing.
        copy.turn = Some(Turn {
            prompt: 99,
            began_at: 1_200,
            says: vec!["prev".into()],
            cancelled: false,
            answering: Answering::default(),
            live_seq: 0,
            live: LiveStream::new("acp-99"),
        });
        copy.door.held.push(("say-after-turn".into(), "next".into()));
        copy.door.said.insert("say-after-turn".into(), Said::Held(1_250));
        copy.door
            .owed
            .push(("say-after-turn".into(), "say-after-turn".into()));
        copy.turn_ended(&mut acp, &json!({"id": 99, "result": {"stopReason": "end_turn"}}))
            .await;
        assert_eq!(
            next_answer(&mut outgoing),
            ("say-after-turn".into(), Some(refusal::START_FAILED.into()))
        );
        assert!(copy.turn.is_none());

        // 4. finish_autonomous() draining held words catches start_held error without crashing.
        copy.autonomous = Some(Autonomous {
            began_at: 1_300,
            hook_driven: true,
            last_activity: Instant::now(),
            cancelled: false,
            live_seq: 0,
            live: LiveStream::new("acp-wake-1300"),
        });
        copy.door.held.push(("say-after-auto".into(), "followup".into()));
        copy.door.said.insert("say-after-auto".into(), Said::Held(1_350));
        copy.door
            .owed
            .push(("say-after-auto".into(), "say-after-auto".into()));
        copy.finish_autonomous(&mut acp, LiveStop::Stop).await;
        assert_eq!(
            next_answer(&mut outgoing),
            ("say-after-auto".into(), Some(refusal::START_FAILED.into()))
        );
        assert!(copy.autonomous.is_none());

        acp.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancel_wire_failure_answers_pending_stops_and_owed_steers() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-door-cancel-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-acp-cancel-fail");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":1}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let host = TestHost;
        let asked = Asked {
            binary: script,
            act: "new".into(),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked, None).await.unwrap();
        acp.stdin = None;

        let (out, mut outgoing) = mpsc::unbounded_channel();
        let (state_tx, _state_rx) = watch::channel(LiveState::default());
        let mut copy = Copy::new(
            &host,
            "ses-cancel".into(),
            None,
            None,
            Arc::new(AtomicBool::new(false)),
            false,
            &json!({}),
            1_000,
            out,
            state_tx,
        );

        let drain_answers = |outgoing: &mut mpsc::UnboundedReceiver<String>| -> Vec<(String, Option<String>)> {
            let mut got = Vec::new();
            while let Ok(text) = outgoing.try_recv() {
                if let PluginFrame::Answer { id, refused, .. } = serde_json::from_str(&text).unwrap()
                {
                    got.push((id, refused));
                }
            }
            got
        };

        // 1. Force-steer while turn runs: cancel wire failure refuses owed steer with START_FAILED.
        copy.turn = Some(Turn {
            prompt: 7,
            began_at: 1_100,
            says: vec!["orig".into()],
            cancelled: false,
            answering: Answering::default(),
            live_seq: 0,
            live: LiveStream::new("acp-7"),
        });
        let err = copy
            .ask(
                &mut acp,
                Ask::Say {
                    id: "steer-1".into(),
                    words: "change course".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                },
            )
            .await;
        assert!(err.is_err(), "broken cancel pipe returns Err to exit keep()");
        assert_eq!(
            drain_answers(&mut outgoing),
            vec![("steer-1".into(), Some(refusal::START_FAILED.into()))]
        );
        assert!(copy.door.held.is_empty());
        assert!(copy.door.owed.is_empty());
        assert!(copy.door.steers.is_empty());

        // 2. Ask::Stop while autonomous runs: cancel wire failure answers stop with NO_ANSWER
        //    and fails any queued held say with START_FAILED.
        copy.turn = None;
        copy.autonomous = Some(Autonomous {
            began_at: 1_200,
            hook_driven: true,
            last_activity: Instant::now(),
            cancelled: false,
            live_seq: 0,
            live: LiveStream::new("acp-wake-1200"),
        });
        copy.door.held.push(("queued-1".into(), "later".into()));
        copy.door.said.insert("queued-1".into(), Said::Held(1_250));
        copy.door.owed.push(("queued-1".into(), "queued-1".into()));
        let err = copy
            .ask(
                &mut acp,
                Ask::Stop {
                    id: "stop-1".into(),
                    say: None,
                },
            )
            .await;
        assert!(err.is_err());
        assert_eq!(
            drain_answers(&mut outgoing),
            vec![
                ("stop-1".into(), Some(refusal::NO_ANSWER.into())),
                ("queued-1".into(), Some(refusal::START_FAILED.into())),
            ]
        );
        assert!(copy.door.stops.is_empty());

        acp.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
