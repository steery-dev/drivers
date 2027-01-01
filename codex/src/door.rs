//! A kept Codex turn behind Steery's plugin door (`Stdin::Held`, PROTOCOL.md §4.4):
//! keeps one `codex app-server` warm across turns, disables all tools under
//! `BareTools::None`, streams `item/agentMessage/delta` and reasoning deltas over
//! `PluginFrame::Live`, and applies `Ask::Pick` model and thinking overrides natively on
//! every `turn/start`.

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
use steery_driver_common::time::now_ms;
use steery_sdk::refusal;
use steery_sdk::wire::door::{Ask, DoorSayMode, LiveStop};
use steery_sdk::wire::harness::{
    BareTools, Dialog, Group, LiveCall, LiveEnded, LiveSettled, LiveState, LiveTurn, Voice,
};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;

use crate::appserver::AppServer;
use crate::turn::{Asked, opening, turn_start};

const STOP_WITHIN: Duration = Duration::from_millis(2500);
const CALL_WITHIN: Duration = Duration::from_secs(5);

struct ActiveTurn {
    id: String,
    began_at: u64,
    says: Vec<String>,
    cancelled: bool,
    live_seq: u32,
    live: LiveStream,
}

struct Copy {
    thread: String,
    model: Option<String>,
    thinking: Option<String>,
    began: u64,
    turn: Option<ActiveTurn>,
    dialog: Option<Dialog>,
    door: KeptDoor,
}

impl Copy {
    fn new(
        thread: String,
        model: Option<String>,
        thinking: Option<String>,
        began: u64,
        live_welcomed: Arc<AtomicBool>,
        out: mpsc::UnboundedSender<String>,
        state: watch::Sender<LiveState>,
    ) -> Self {
        Self {
            thread,
            model,
            thinking,
            began,
            turn: None,
            dialog: None,
            door: KeptDoor::new(live_welcomed, out, state),
        }
    }

    fn idle(&self) -> bool {
        self.turn.is_none() && self.door.held.is_empty()
    }

    fn rotate_live_for_tool(&mut self, at: u64) {
        if !self.door.streams_live() {
            return;
        }
        let frames = if let Some(turn) = self.turn.as_mut() {
            if turn.live.has_activity() {
                let ended = turn
                    .live
                    .finish_all(LiveStop::ToolUse, at, std::time::Instant::now());
                turn.live_seq = turn.live_seq.saturating_add(1);
                turn.live = LiveStream::new(format!("codex-{}-{}", turn.id, turn.live_seq));
                ended
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        self.door.send_frames(frames);
    }

    /// Rotate `turn.live` when Codex transitions to a different item id (for example
    /// `reasoning` -> `agentMessage` without an intervening tool call) so each item's live
    /// frames carry its own rollout item id rather than staying frozen on the reasoning id.
    fn switch_live_message(&mut self, item_id: &str) {
        let now = now_ms();
        let instant = std::time::Instant::now();
        let streams = self.door.streams_live();
        let ended = if let Some(turn) = self.turn.as_mut() {
            if turn.live.has_activity() && turn.live.message() != item_id {
                let out = if streams {
                    turn.live.finish_all(LiveStop::Stop, now, instant)
                } else {
                    Vec::new()
                };
                turn.live = LiveStream::new(item_id);
                out
            } else {
                turn.live.set_message(item_id);
                Vec::new()
            }
        } else {
            Vec::new()
        };
        self.door.send_frames(ended);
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
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            calls: self.door.calls.clone(),
            ended: self.door.ended.iter().cloned().collect(),
            dialog: self.dialog.clone(),
            settled: self.door.settled.iter().cloned().collect(),
            ..LiveState::default()
        };
        self.door.publish(state);
    }

    async fn start_turn(
        &mut self,
        server: &mut AppServer,
        says: Vec<(String, String)>,
    ) -> Result<(), String> {
        let words = says
            .iter()
            .map(|(_, w)| w.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let started = server
            .call_within(
                "turn/start",
                turn_start(
                    &self.thread,
                    &words,
                    self.model.as_deref(),
                    self.thinking.as_deref(),
                ),
                CALL_WITHIN,
            )
            .await
            .map_err(|e| e.to_string())?;
        let turn_id = started
            .pointer("/turn/id")
            .and_then(Value::as_str)
            .ok_or("codex app-server named no turn")?
            .to_owned();
        let at = now_ms();
        let ids: Vec<String> = says.into_iter().map(|(id, _)| id).collect();
        self.door.mark_taken(&ids, at);
        self.turn = Some(ActiveTurn {
            live_seq: 0,
            live: LiveStream::new(format!("codex-{turn_id}")),
            id: turn_id,
            began_at: at,
            says: ids,
            cancelled: false,
        });
        self.door.parked = false;
        self.publish();
        Ok(())
    }

    async fn start_held(&mut self, server: &mut AppServer) -> Result<(), String> {
        let (held, ids) = self.door.take_held();
        if let Err(why) = self.start_turn(server, held).await {
            let word = crate::drive::door_refusal(&why);
            self.door.fail_says_with(&ids, word, &why);
            self.publish();
            return Err(why);
        }
        Ok(())
    }

    async fn interrupt(&mut self, server: &mut AppServer) -> Result<bool, String> {
        let Some(turn) = self.turn.as_mut().filter(|t| !t.cancelled) else {
            return Ok(false);
        };
        turn.cancelled = true;
        match server
            .call_within(
                "turn/interrupt",
                json!({"threadId": self.thread, "turnId": turn.id}),
                CALL_WITHIN,
            )
            .await
        {
            Ok(_) | Err(crate::appserver::Failed::Rpc { .. }) => Ok(true),
            Err(err) => {
                let why = err.to_string();
                self.door.fail_cancel(&why);
                self.publish();
                Err(why)
            }
        }
    }

    async fn end(&mut self, server: &mut AppServer) -> Result<bool, String> {
        self.door.ending = true;
        self.dialog = None;
        self.door.drop_held();
        self.publish();
        self.interrupt(server).await
    }

    async fn message(&mut self, server: &mut AppServer, message: Value) -> Result<(), String> {
        let method = message.get("method").and_then(Value::as_str);
        let params = message.get("params");
        if params
            .and_then(|p| p.get("threadId"))
            .and_then(Value::as_str)
            .is_some_and(|tid| tid != self.thread)
        {
            return Ok(());
        }
        match method {
            Some("item/started") => {
                let Some(item) = params.and_then(|p| p.get("item")) else {
                    return Ok(());
                };
                match item.get("type").and_then(Value::as_str) {
                    Some("agentMessage" | "reasoning") => {
                        if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                            self.switch_live_message(item_id);
                        }
                    }
                    _ => {
                        let now = now_ms();
                        if let Some(live_call) = codex_live_call(item, now) {
                            self.rotate_live_for_tool(now);
                            if !self.door.calls.iter().any(|c| c.id == live_call.id) {
                                self.door.calls.push(live_call);
                                self.publish();
                            }
                        }
                    }
                }
            }
            Some("item/completed") => {
                if let Some(item_id) = params
                    .and_then(|p| p.pointer("/item/id"))
                    .and_then(Value::as_str)
                    && let Some(pos) = self.door.calls.iter().position(|c| c.id == item_id)
                {
                    self.door.calls.remove(pos);
                    self.door.push_ended(LiveEnded {
                        id: item_id.to_owned(),
                        at: now_ms(),
                    });
                    self.publish();
                }
            }
            Some("item/commandExecution/outputDelta" | "item/fileChange/outputDelta") => {
                let item_id = params
                    .and_then(|p| p.get("itemId").or_else(|| p.get("callId")))
                    .and_then(Value::as_str);
                let delta = params.and_then(|p| p.get("delta")).and_then(Value::as_str);
                if let (Some(id), Some(delta)) = (item_id, delta)
                    && let Some(call) = self.door.calls.iter_mut().find(|c| c.id == id)
                    && let Some(next) = live_call::append_output_tail(call.output.as_deref(), delta)
                {
                    call.output = Some(next);
                    call.output_at = Some(now_ms());
                    self.publish();
                }
            }
            Some("item/mcpToolCall/progress") => {
                let item_id = params
                    .and_then(|p| p.get("itemId").or_else(|| p.get("callId")))
                    .and_then(Value::as_str);
                let msg = params
                    .and_then(|p| p.get("message").or_else(|| p.get("progress")))
                    .and_then(Value::as_str);
                if let (Some(id), Some(msg)) = (item_id, msg)
                    && let Some(call) = self.door.calls.iter_mut().find(|c| c.id == id)
                    && let Some(next) = live_call::bound_output_tail(msg)
                {
                    call.output = Some(next);
                    call.output_at = Some(now_ms());
                    self.publish();
                }
            }
            Some("item/agentMessage/delta") => {
                if self.door.streams_live()
                    && let Some(delta) = params.and_then(|p| p.get("delta")).and_then(Value::as_str)
                {
                    if let Some(id) = params.and_then(|p| p.get("itemId")).and_then(Value::as_str) {
                        self.switch_live_message(id);
                    }
                    let frame = self.turn.as_mut().and_then(|turn| {
                        turn.live
                            .push(Voice::Agent, delta, now_ms(), std::time::Instant::now())
                    });
                    if let Some(frame) = frame {
                        self.door.send_frame(frame);
                    }
                }
            }
            Some("item/reasoning/summaryPartAdded") => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.live.separate(Voice::Thought, "\n\n");
                }
            }
            Some("item/reasoning/summaryTextDelta" | "item/reasoning/textDelta") => {
                if self.door.streams_live()
                    && let Some(delta) = params.and_then(|p| p.get("delta")).and_then(Value::as_str)
                {
                    if let Some(id) = params.and_then(|p| p.get("itemId")).and_then(Value::as_str) {
                        self.switch_live_message(id);
                    }
                    let frame = self.turn.as_mut().and_then(|turn| {
                        turn.live
                            .push(Voice::Thought, delta, now_ms(), std::time::Instant::now())
                    });
                    if let Some(frame) = frame {
                        self.door.send_frame(frame);
                    }
                }
            }
            Some("thread/status/changed") => {
                let next = params
                    .and_then(|p| p.get("status"))
                    .and_then(crate::router::dialog_from_status);
                let updated = match (next, self.dialog.as_ref()) {
                    (Some((kind, title)), Some(current)) if current.kind == kind => Some(Dialog {
                        kind,
                        title: title.to_owned(),
                        since: current.since,
                    }),
                    (Some((kind, title)), _) => Some(Dialog {
                        kind,
                        title: title.to_owned(),
                        since: now_ms(),
                    }),
                    (None, _) => None,
                };
                if self.dialog != updated {
                    self.dialog = updated;
                    self.publish();
                }
            }
            Some("turn/completed") => {
                let done_id = params
                    .and_then(|p| p.pointer("/turn/id"))
                    .and_then(Value::as_str);
                if self
                    .turn
                    .as_ref()
                    .is_some_and(|t| done_id.is_none() || done_id == Some(t.id.as_str()))
                {
                    let mut turn = self.turn.take().expect("checked");
                    let status = params
                        .and_then(|p| p.pointer("/turn/status"))
                        .and_then(Value::as_str)
                        .unwrap_or("completed");
                    let error = params
                        .and_then(|p| p.pointer("/turn/error/message"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let (failed, error, stop) = if turn.cancelled {
                        (false, None, LiveStop::Aborted)
                    } else {
                        match status {
                            "completed" => (false, None, LiveStop::Stop),
                            "interrupted" => (false, None, LiveStop::Aborted),
                            _ => (true, error, LiveStop::Error),
                        }
                    };
                    let at = now_ms();
                    if self.door.streams_live() {
                        self.door.send_frames(turn.live.finish_all(
                            stop,
                            at,
                            std::time::Instant::now(),
                        ));
                    }
                    self.door.calls.clear();
                    self.dialog = None;
                    self.door.push_settled(LiveSettled {
                        began_at: turn.began_at,
                        at,
                        says: turn.says,
                        failed,
                        error,
                    });
                    self.door.resolve_stops(true);
                    if self.door.parked || self.door.ending {
                        self.door.drop_held();
                    } else if !self.door.held.is_empty() {
                        let _ = self.start_held(server).await;
                    }
                    self.publish();
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn ask(&mut self, server: &mut AppServer, ask: Ask) -> Result<(), String> {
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
                    "Codex",
                    throw.as_deref(),
                ) == SayCheck::Handled
                {
                    return Ok(());
                }
                if self.turn.is_none() {
                    match self.start_turn(server, vec![(id.clone(), words)]).await {
                        Ok(()) => {
                            if let Some(Said::Taken(q, t)) = self.door.said.get(&id).cloned() {
                                self.door.reply(&id, Ok(taken_value(q, t)));
                            }
                        }
                        Err(why) => {
                            let word = crate::drive::door_refusal(&why);
                            self.door
                                .fail_says_with(std::slice::from_ref(&id), word, &why);
                            self.door.reply(&id, Err((word, why)));
                            self.publish();
                        }
                    }
                } else if mode == DoorSayMode::Steer {
                    // Force-steer immediately: interrupt whatever turn or tool runs so
                    // `turn/completed` starts the new turn with these words at once.
                    self.door.hold_steer(
                        id,
                        words,
                        now_ms(),
                        Some(Instant::now() + STOP_WITHIN),
                    );
                    self.interrupt(server).await?;
                    self.publish();
                } else {
                    self.door.queue_say(id, words, now_ms());
                    self.publish();
                }
            }
            Ask::Pick {
                model, thinking, ..
            } => {
                if model.is_some() || thinking.is_some() {
                    let listed = match crate::drive::list_within(server, CALL_WITHIN).await {
                        Ok(listed) => listed,
                        Err(why) => {
                            self.door.reply(&id, Err((refusal::START_FAILED, why)));
                            return Ok(());
                        }
                    };
                    let effective_model = model
                        .as_deref()
                        .or(self.model.as_deref())
                        .or_else(|| listed.first().map(|m| m.model.as_str()))
                        .unwrap_or_default();
                    if let Err((word, why)) = crate::drive::offered_selection(
                        &listed,
                        model.as_deref(),
                        thinking.as_deref(),
                        effective_model,
                    ) {
                        self.door.reply(&id, Err((word, why)));
                        return Ok(());
                    }
                }
                let same = crate::turn::same_model(model.as_deref(), self.model.as_deref());
                if let Some(m) = model {
                    self.model = Some(m);
                }
                if let Some(t) = thinking {
                    self.thinking = Some(t);
                } else if !same {
                    self.thinking = None;
                }
                self.publish();
                self.door.reply(
                    &id,
                    Ok(picked_value(self.model.clone(), self.thinking.clone())),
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
                self.door.stops.push((id, Instant::now() + STOP_WITHIN));
                self.interrupt(server).await?;
            }
            Ask::Force { say, .. } => {
                if !self.door.promote_forced(&id, &say) {
                    return Ok(());
                }
                if self.turn.is_none() {
                    if let Err(why) = self.start_held(server).await {
                        let word = crate::drive::door_refusal(&why);
                        self.door.reply(&id, Err((word, why)));
                        return Ok(());
                    }
                    self.door.reply(&id, Ok(stopped_value(false)));
                } else {
                    self.door.stops.push((id, Instant::now() + STOP_WITHIN));
                    self.interrupt(server).await?;
                }
            }
            Ask::Compact { .. } => {
                let answer = match self.turn {
                    Some(_) => Err((
                        steery_driver_common::door::HARNESS_BUSY,
                        "Codex runs a turn of the conversation".into(),
                    )),
                    None => Ok(compacted_value(self.began)),
                };
                self.door.reply(&id, answer);
            }
        }
        Ok(())
    }
}

pub async fn keep(asked: Asked) -> Result<(), String> {
    let url = asked.door.clone().unwrap_or_default();
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read where the turn runs: {e}"))?;
    let worktree = match asked.worktree && asked.act != "continue" {
        true => crate::turn::made(&cwd).await?,
        false => None,
    };
    let place = worktree.as_deref().unwrap_or(&cwd);
    let mut terms = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupts = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    let bare_system = asked.bare_system()?;
    let mut server = AppServer::open(asked.command()?, false)
        .await
        .map_err(|e| e.to_string())?;
    let sandbox = match (bare_system.is_some(), asked.bare_tools) {
        (true, BareTools::None) => Some("read-only"),
        (true, BareTools::Shell) => Some("workspace-write"),
        (false, _) => Some("danger-full-access"),
    };
    let bare = match &bare_system {
        Some(system) => Some((
            system.as_str(),
            crate::drive::bare_config(&asked.codex, place, asked.bare_tools)
                .await
                .map_err(|e| e.to_string())?,
        )),
        None => None,
    };
    let session_id = asked.id.as_deref().filter(|_| asked.act == "continue");
    let extra_config = match (bare.is_none(), asked.steery_config.as_deref()) {
        (true, Some(config)) => {
            let state = crate::turn::config_state(&mut server, place).await?;
            let servers = state
                .get("mcp_servers")
                .and_then(Value::as_object)
                .map(|servers| servers.keys().cloned().collect())
                .unwrap_or_default();
            Some(crate::turn::steery_mcp(config, servers, session_id)?)
        }
        _ => None,
    };
    let (method, params) = opening(
        &asked.act,
        asked.id.as_deref(),
        place,
        sandbox,
        bare,
        extra_config,
    )?;
    let (thread, opened_model, opened_effort) =
        asked.open_thread_state(&mut server, method, params).await?;
    let (model, thinking) = crate::turn::resolve_selection(
        asked.model,
        asked.thinking,
        opened_model,
        opened_effort,
    );
    let began = now_ms();
    let (out, outgoing) = mpsc::unbounded_channel();
    let (state, watched) = watch::channel(LiveState::default());
    let (told, mut heard) = mpsc::unbounded_channel();
    let live_welcomed = Arc::new(AtomicBool::new(false));
    let mut copy = Copy::new(
        thread.clone(),
        model,
        thinking,
        began,
        Arc::clone(&live_welcomed),
        out,
        state,
    );
    copy.publish();
    let linked = tokio::spawn(link(
        url,
        asked.steery_config.clone(),
        Hello {
            harness: "codex".into(),
            session: thread,
            cwd: place.to_path_buf(),
        },
        watched,
        outgoing,
        told,
        Arc::clone(&live_welcomed),
    ));
    let mut ending: Option<Instant> = None;
    let outcome = loop {
        if ending.is_some() && copy.turn.is_none() {
            break Ok(());
        }
        let stops = async {
            match copy.door.next_wait_deadline() {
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
        let ended = async {
            match ending {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            msg = server.recv() => match msg {
                Ok(msg) => copy.message(&mut server, msg).await?,
                Err(e) => break Err(e.to_string()),
            },
            heard = heard.recv() => match heard {
                Some(Heard::Ask(ask)) => copy.ask(&mut server, ask).await?,
                Some(Heard::Gone(why)) => break Err(format!("{}: the door closed: {why}", refusal::UNCLASSIFIED)),
                None => break Err(format!("{}: the door's link ended", refusal::UNCLASSIFIED)),
            },
            () = stops => copy.door.expire_waits(),
            () = live_flush => copy.flush_live(),
            _ = terms.recv() => match ending {
                Some(_) => break Ok(()),
                None => {
                    ending = Some(Instant::now() + Duration::from_secs(15));
                    copy.end(&mut server).await?;
                }
            },
            _ = interrupts.recv() => match ending {
                Some(_) => break Ok(()),
                None => {
                    ending = Some(Instant::now() + Duration::from_secs(15));
                    copy.end(&mut server).await?;
                }
            },
            () = ended => break Ok(()),
        }
    };
    drop(copy);
    let _ = tokio::time::timeout(DIAL_WITHIN, linked).await;
    server.close().await;
    outcome
}

fn codex_live_call(item: &Value, since: u64) -> Option<LiveCall> {
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let kind = item.get("type").and_then(Value::as_str)?;
    match kind {
        "commandExecution" => {
            let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
            let detail = live_call::extract_detail("exec_command", &json!({"cmd": cmd}));
            Some(LiveCall {
                id: id.to_owned(),
                tool: "exec_command".to_owned(),
                since,
                group: Some(Group::Shell),
                server: None,
                detail,
                about: None,
                output: None,
                output_at: None,
                children: Vec::new(),
                jobs: Vec::new(),
            })
        }
        "mcpToolCall" => {
            let server = item.get("server").and_then(Value::as_str)?;
            let name = item.get("tool").and_then(Value::as_str)?;
            let tool = crate::calls::spelled(name, Some(&format!("mcp__{server}")));
            let input = item.get("arguments").cloned().unwrap_or(Value::Null);
            let parsed = crate::calls::call(id, &tool, input);
            let detail = live_call::extract_detail(&parsed.tool, &parsed.input);
            let about = live_call::extract_about(
                &parsed.tool,
                &parsed.input,
                None,
                detail.as_deref(),
            );
            Some(LiveCall {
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
            })
        }
        "fileChange" => {
            let paths: Vec<&str> = item
                .get("changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|c| c.get("path").and_then(Value::as_str))
                .collect();
            let detail = (!paths.is_empty())
                .then(|| live_call::cap_chars(&paths.join(", "), live_call::DETAIL_MAX));
            Some(LiveCall {
                id: id.to_owned(),
                tool: "apply_patch".to_owned(),
                since,
                group: Some(Group::FilesEdit),
                server: None,
                detail,
                about: None,
                output: None,
                output_at: None,
                children: Vec::new(),
                jobs: Vec::new(),
            })
        }
        "webSearch" => {
            let detail = item
                .get("query")
                .and_then(Value::as_str)
                .map(|q| live_call::cap_chars(q, live_call::DETAIL_MAX));
            Some(LiveCall {
                id: id.to_owned(),
                tool: "web_search".to_owned(),
                since,
                group: Some(Group::Web),
                server: None,
                detail,
                about: None,
                output: None,
                output_at: None,
                children: Vec::new(),
                jobs: Vec::new(),
            })
        }
        "collabToolCall" => {
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .unwrap_or("spawn_agent")
                .to_owned();
            let detail = item
                .get("prompt")
                .and_then(Value::as_str)
                .map(|p| live_call::cap_chars(p, live_call::DETAIL_MAX));
            Some(LiveCall {
                id: id.to_owned(),
                tool,
                since,
                group: Some(Group::Agents),
                server: None,
                detail,
                about: None,
                output: None,
                output_at: None,
                children: Vec::new(),
                jobs: Vec::new(),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use futures_util::{SinkExt, StreamExt};
    use steery_sdk::wire::door::{self, DoorMode, PluginFrame, RuntimeFrame};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::TcpListener;

    /// A kept tool-less Codex door disables shell tools, streams `item/agentMessage/delta`
    /// over `PluginFrame::Live` with the rollout item id before `State { settled }`, and
    /// applies `Ask::Pick` model/thinking overrides natively on the next `turn/start`.
    #[tokio::test]
    async fn kept_door_streams_live_deltas_and_applies_pick() {
        let dir = std::env::temp_dir().join(format!("steery-codex-door-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("fake-codex");
        let bare_file = dir.join("bare-system.txt");
        let turns_log = dir.join("turns.log");
        let thread_log = dir.join("thread.log");
        std::fs::write(&bare_file, "Draw JSON strokes only.").unwrap();
        std::fs::write(
            &codex,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

if len(sys.argv) > 1 and sys.argv[1] == "features":
    print("shell_tool stable true")
    print("unified_exec stable true")
    sys.exit(0)
if "mcp" in sys.argv[1:]:
    print("[]")
    sys.exit(0)

turns_log = {turns_log:?}
thread_log = {thread_log:?}

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {{}}
    if method == "initialize":
        send({{"id": mid, "result": {{"userAgent": "fake-codex"}}}})
    elif method == "config/read":
        send({{"id": mid, "result": {{"config": {{"features": {{"shell_tool": True, "unified_exec": True}}}}}}}})
    elif method == "model/list":
        send({{"id": mid, "result": {{"data": [
            {{"model": "gpt-5.4", "isDefault": True, "supportedReasoningEfforts": [{{"reasoningEffort": "low"}}, {{"reasoningEffort": "medium"}}, {{"reasoningEffort": "high"}}, {{"reasoningEffort": "xhigh"}}]}},
            {{"model": "gpt-5.4-mini", "supportedReasoningEfforts": [{{"reasoningEffort": "low"}}, {{"reasoningEffort": "medium"}}, {{"reasoningEffort": "high"}}]}}
        ]}}}})
    elif method == "thread/start":
        with open(thread_log, "w") as f:
            json.dump(params, f)
        send({{"id": mid, "result": {{"thread": {{"id": "thr-bare-1"}}}}}})
    elif method == "turn/start":
        with open(turns_log, "a") as f:
            f.write(json.dumps(params) + "\n")
        tid = "turn-1"
        send({{"id": mid, "result": {{"turn": {{"id": tid}}}}}})
        send({{"method": "item/started", "params": {{"threadId": "thr-bare-1", "item": {{"id": "msg_codex_1", "type": "agentMessage"}}}}}})
        send({{"method": "item/agentMessage/delta", "params": {{"threadId": "thr-bare-1", "itemId": "msg_codex_1", "delta": "{{\"op\":\"shape\"}}\n"}}}})
        send({{"method": "turn/completed", "params": {{"threadId": "thr-bare-1", "turn": {{"id": tid, "status": "completed"}}}}}})
"#,
                turns_log = turns_log,
                thread_log = thread_log,
            ),
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("ws://{addr}/door");

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let hello: PluginFrame = serde_json::from_str(first.as_str()).unwrap();
            assert!(matches!(
                hello,
                PluginFrame::Hello {
                    ref harness,
                    ref session_id,
                    mode: DoorMode::Rpc,
                    ..
                } if harness == "codex" && session_id == "thr-bare-1"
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

            // Pick a model before saying anything; Codex applies it natively on turn/start.
            let pick = RuntimeFrame::Ask(Ask::Pick {
                id: "p1".into(),
                model: Some("gpt-5.4-mini".into()),
                thinking: Some("low".into()),
            });
            ws.send(Message::text(serde_json::to_string(&pick).unwrap()))
                .await
                .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(text.as_str()).unwrap()
                    && id == "p1"
                {
                    assert_eq!(ok.unwrap()["model"], "gpt-5.4-mini");
                    break;
                }
            }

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

            let mut live_message = None;
            let mut live_text = String::new();
            let mut live_stop = None;
            let mut settled = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(text.as_str()).unwrap() {
                    PluginFrame::Live(live) => {
                        live_message = Some(live.message);
                        for p in live.parts {
                            if p.voice == Voice::Agent {
                                live_text.push_str(&p.text);
                            }
                        }
                        if let Some(end) = live.end {
                            live_stop = Some(end.stop);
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
            assert_eq!(live_message.as_deref(), Some("msg_codex_1"));
            assert_eq!(live_text, "{\"op\":\"shape\"}\n");
            assert_eq!(live_stop, Some(LiveStop::Stop));

            let close = CloseFrame {
                code: CloseCode::from(4410),
                reason: "done".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
        });

        let asked = Asked {
            codex,
            act: "new".into(),
            id: None,
            worktree: false,
            model: Some("gpt-5.4".into()),
            thinking: None,
            bare: None,
            bare_file: Some(bare_file),
            bare_tools: BareTools::None,
            inbox: None,
            door: Some(url),
            steery_config: None,
            folder: None,
            rollout: None,
        };
        let _ = keep(asked).await;
        server.await.unwrap();

        let thread: Value =
            serde_json::from_str(&std::fs::read_to_string(&thread_log).unwrap()).unwrap();
        assert_eq!(thread["sandbox"], "read-only");
        assert_eq!(thread["config"]["features.shell_tool"], false);
        assert_eq!(thread["config"]["features.unified_exec"], false);
        let turn: Value = serde_json::from_str(
            std::fs::read_to_string(&turns_log)
                .unwrap()
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(turn["model"], "gpt-5.4-mini");
        assert_eq!(turn["effort"], "low");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A kept full coding Codex turn streams reasoning summaries (joining summary parts with
    /// `\n\n`), populates Protocol 28 `LiveCall` for `commandExecution`, streams bounded live
    /// `outputDelta` into `LiveCall.output`, and moves completed calls into `LiveState.ended`.
    #[tokio::test]
    async fn kept_door_streams_reasoning_and_rich_command_output() {
        use std::os::unix::fs::PermissionsExt;
        use steery_sdk::wire::door::DoorSayMode;

        let dir = std::env::temp_dir().join(format!("codex-door-coding-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("codex");
        std::fs::write(
            &codex,
            r#"#!/usr/bin/env python3
import json, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"id": mid, "result": {"userAgent": "codex-fake/1.0"}})
    elif method == "model/list":
        send({"id": mid, "result": {"data": [
            {"model": "gpt-5.4", "isDefault": True, "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}, {"reasoningEffort": "xhigh"}]},
            {"model": "gpt-5.4-mini", "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}]}
        ]}})
    elif method == "thread/start":
        send({"id": mid, "result": {"thread": {"id": "thr-code-1"}}})
    elif method == "turn/start":
        tid = "turn-code-1"
        send({"id": mid, "result": {"turn": {"id": tid}}})
        send({"method": "item/started", "params": {"threadId": "thr-code-1", "item": {"id": "rsn_1", "type": "reasoning"}}})
        send({"method": "item/reasoning/summaryTextDelta", "params": {"threadId": "thr-code-1", "itemId": "rsn_1", "delta": "Checking door."}})
        send({"method": "item/reasoning/summaryPartAdded", "params": {"threadId": "thr-code-1", "itemId": "rsn_1"}})
        send({"method": "item/reasoning/summaryTextDelta", "params": {"threadId": "thr-code-1", "itemId": "rsn_1", "delta": "Running tests."}})
        send({"method": "item/started", "params": {"threadId": "thr-code-1", "item": {"id": "cmd_1", "type": "commandExecution", "command": "cargo test -p codex"}}})
        send({"method": "thread/status/changed", "params": {"threadId": "thr-code-1", "status": {"type": "active", "activeFlags": ["waitingOnApproval"]}}})
        time.sleep(0.05)
        send({"method": "thread/status/changed", "params": {"threadId": "thr-code-1", "status": {"type": "active", "activeFlags": []}}})
        send({"method": "item/commandExecution/outputDelta", "params": {"threadId": "thr-code-1", "itemId": "cmd_1", "delta": "test door::wake ... ok\n"}})
        time.sleep(0.08)
        send({"method": "item/completed", "params": {"threadId": "thr-code-1", "item": {"id": "cmd_1", "type": "commandExecution", "status": "completed"}}})
        send({"method": "item/started", "params": {"threadId": "thr-code-1", "item": {"id": "msg_1", "type": "agentMessage"}}})
        send({"method": "item/agentMessage/delta", "params": {"threadId": "thr-code-1", "itemId": "msg_1", "delta": "Done."}})
        send({"method": "turn/completed", "params": {"threadId": "thr-code-1", "turn": {"id": tid, "status": "completed"}}})
"#,
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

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
            let mut saw_call_with_output = None;
            let mut saw_dialog = None;
            let mut dialog_cleared_at_settle = false;
            let mut saw_ended = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(text.as_str()).unwrap() {
                    PluginFrame::Live(live) => {
                        for p in live.parts {
                            match p.voice {
                                Voice::Thought => thought.push_str(&p.text),
                                Voice::Agent => agent.push_str(&p.text),
                                _ => {}
                            }
                        }
                    }
                    PluginFrame::State { state } => {
                        if let Some(dialog) = state.dialog.clone() {
                            saw_dialog = Some(dialog);
                        }
                        if let Some(c) = state
                            .calls
                            .iter()
                            .find(|c| c.id == "cmd_1" && c.output.is_some())
                        {
                            saw_call_with_output = Some(c.clone());
                        }
                        if state.ended.iter().any(|e| e.id == "cmd_1") {
                            saw_ended = true;
                        }
                        if !state.settled.is_empty() {
                            dialog_cleared_at_settle = state.dialog.is_none();
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert_eq!(thought, "Checking door.\n\nRunning tests.");
            assert_eq!(agent, "Done.");
            let dialog = saw_dialog.expect("expected LiveState.dialog from thread/status/changed");
            assert_eq!(dialog.kind, steery_sdk::wire::harness::DialogKind::Confirm);
            assert!(dialog_cleared_at_settle, "dialog must clear once turn settles");
            let call = saw_call_with_output.expect("expected LiveCall with outputDelta");
            assert_eq!(call.group, Some(steery_sdk::wire::harness::Group::Shell));
            assert_eq!(call.detail.as_deref(), Some("cargo test -p codex"));
            assert!(
                call.output
                    .as_deref()
                    .is_some_and(|o| o.contains("test door::wake ... ok")),
                "unexpected call output: {:?}",
                call.output
            );
            assert!(call.output_at.is_some());
            assert!(saw_ended, "expected cmd_1 in LiveState.ended");
            let close = CloseFrame {
                code: CloseCode::from(4410),
                reason: "done".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
        });

        let asked = Asked {
            codex,
            act: "new".into(),
            id: None,
            worktree: false,
            model: Some("gpt-5.4".into()),
            thinking: None,
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            inbox: None,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.clone()),
            rollout: None,
        };
        let _ = keep(asked).await;
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn kept_door_force_steers_immediately_via_turn_interrupt() {
        use std::os::unix::fs::PermissionsExt;
        use steery_sdk::wire::door::DoorSayMode;

        let dir = std::env::temp_dir().join(format!("codex-door-steer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("codex");
        let log = dir.join("rpc.log");
        std::fs::write(
            &codex,
            format!(
                r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def note(method):
    with open({log:?}, "a") as f:
        f.write(method + "\n")

turn_seq = 0
active = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method:
        note(method)
    if method == "initialize":
        send({{"id": mid, "result": {{"userAgent": "codex-fake/1.0"}}}})
    elif method == "thread/start":
        send({{"id": mid, "result": {{"thread": {{"id": "thr-steer-1"}}}}}})
    elif method == "turn/start":
        turn_seq += 1
        tid = f"turn-{{turn_seq}}"
        send({{"id": mid, "result": {{"turn": {{"id": tid}}}}}})
        text = msg["params"]["input"][0]["text"]
        if text == "long tool":
            active = tid
            send({{"method": "item/started", "params": {{"threadId": "thr-steer-1", "item": {{"id": "cmd_1", "type": "commandExecution", "command": "sleep 30"}}}}}})
        else:
            active = None
            send({{"method": "item/started", "params": {{"threadId": "thr-steer-1", "item": {{"id": "msg_2", "type": "agentMessage"}}}}}})
            send({{"method": "item/agentMessage/delta", "params": {{"threadId": "thr-steer-1", "itemId": "msg_2", "delta": "steered:" + text}}}})
            send({{"method": "turn/completed", "params": {{"threadId": "thr-steer-1", "turn": {{"id": tid, "status": "completed"}}}}}})
    elif method == "turn/interrupt":
        send({{"id": mid, "result": {{}}}})
        if active:
            tid = active
            active = None
            send({{"method": "turn/completed", "params": {{"threadId": "thr-steer-1", "turn": {{"id": tid, "status": "interrupted"}}}}}})
"#,
                log = log.display().to_string(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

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
            let mut saw_steered = false;
            let mut settled = 0usize;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(&text).unwrap() {
                    PluginFrame::Answer { id, ok, refused, .. } if id == "s2" => {
                        assert_eq!(refused, None);
                        assert!(ok.unwrap().get("taken_at").is_some());
                        assert!(t0.elapsed() < Duration::from_millis(500));
                        s2_taken = true;
                    }
                    PluginFrame::Live(live) => {
                        if live.parts.iter().any(|p| p.text.contains("steered:pivot now")) {
                            saw_steered = true;
                        }
                    }
                    PluginFrame::State { state } => {
                        settled = state.settled.len();
                        if s2_taken && saw_steered && settled >= 2 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            assert!(s2_taken && saw_steered && settled >= 2);
            let close = CloseFrame {
                code: CloseCode::from(4410),
                reason: "done".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
        });

        let asked = Asked {
            codex,
            act: "new".into(),
            id: None,
            worktree: false,
            model: Some("gpt-5.4".into()),
            thinking: None,
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            inbox: None,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.clone()),
            rollout: None,
        };
        let _ = keep(asked).await;
        server.await.unwrap();

        let methods = std::fs::read_to_string(&log).unwrap();
        assert!(
            methods.lines().any(|m| m == "turn/interrupt"),
            "mid-tool steer must call turn/interrupt immediately: {methods}"
        );
        assert!(
            !methods.lines().any(|m| m == "turn/steer"),
            "immediate force-steer must not defer to soft turn/steer: {methods}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When a Codex reasoning item transitions straight into an `agentMessage` without an
    /// intervening tool call, `LiveStream` must rotate so `Voice::Thought` frames carry the
    /// reasoning id and `Voice::Agent` frames carry the `agentMessage` rollout id.
    #[tokio::test]
    async fn kept_door_rotates_live_message_id_from_reasoning_to_agent_message() {
        use std::os::unix::fs::PermissionsExt;
        use steery_sdk::wire::door::DoorSayMode;

        let dir = std::env::temp_dir().join(format!("codex-door-rsn-msg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("codex");
        std::fs::write(
            &codex,
            r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"id": mid, "result": {"userAgent": "codex-fake/1.0"}})
    elif method == "model/list":
        send({"id": mid, "result": {"data": [
            {"model": "gpt-5.4", "isDefault": True, "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}, {"reasoningEffort": "xhigh"}]},
            {"model": "gpt-5.4-mini", "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}]}
        ]}})
    elif method == "thread/start":
        send({"id": mid, "result": {"thread": {"id": "thr-rsn-1"}}})
    elif method == "turn/start":
        tid = "turn-rsn-1"
        send({"id": mid, "result": {"turn": {"id": tid}}})
        send({"method": "item/started", "params": {"threadId": "thr-rsn-1", "item": {"id": "rsn_1", "type": "reasoning"}}})
        send({"method": "item/reasoning/summaryTextDelta", "params": {"threadId": "thr-rsn-1", "itemId": "rsn_1", "delta": "Thinking first."}})
        send({"method": "item/started", "params": {"threadId": "thr-rsn-1", "item": {"id": "msg_1", "type": "agentMessage"}}})
        send({"method": "item/agentMessage/delta", "params": {"threadId": "thr-rsn-1", "itemId": "msg_1", "delta": "Final answer."}})
        send({"method": "turn/completed", "params": {"threadId": "thr-rsn-1", "turn": {"id": tid, "status": "completed"}}})
"#,
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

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
            let say = RuntimeFrame::Ask(Ask::Say {
                id: "s1".into(),
                words: "think and reply".into(),
                mode: DoorSayMode::Steer,
                idle: false,
                throw: Some("t1".into()),
            });
            ws.send(Message::text(serde_json::to_string(&say).unwrap()))
                .await
                .unwrap();

            let mut thought_ids = Vec::new();
            let mut agent_ids = Vec::new();
            let mut thought_text = String::new();
            let mut agent_text = String::new();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(text.as_str()).unwrap() {
                    PluginFrame::Live(live) => {
                        for p in live.parts {
                            match p.voice {
                                Voice::Thought => {
                                    thought_ids.push(live.message.clone());
                                    thought_text.push_str(&p.text);
                                }
                                Voice::Agent => {
                                    agent_ids.push(live.message.clone());
                                    agent_text.push_str(&p.text);
                                }
                                _ => {}
                            }
                        }
                    }
                    PluginFrame::State { state } if !state.settled.is_empty() => break,
                    _ => {}
                }
            }
            assert_eq!(thought_text, "Thinking first.");
            assert_eq!(agent_text, "Final answer.");
            assert!(!thought_ids.is_empty());
            assert!(
                thought_ids.iter().all(|id| id == "rsn_1"),
                "Voice::Thought frames must carry reasoning id: {thought_ids:?}"
            );
            assert!(!agent_ids.is_empty());
            assert!(
                agent_ids.iter().all(|id| id == "msg_1"),
                "Voice::Agent frames must carry agentMessage id, not reasoning id: {agent_ids:?}"
            );
            let close = CloseFrame {
                code: CloseCode::from(4410),
                reason: "done".into(),
            };
            let _ = ws.send(Message::Close(Some(close))).await;
        });

        let asked = Asked {
            codex,
            act: "new".into(),
            id: None,
            worktree: false,
            model: Some("gpt-5.4".into()),
            thinking: None,
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            inbox: None,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.clone()),
            rollout: None,
        };
        let _ = keep(asked).await;
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelled_failed_status_held_start_error_and_pick_thinking_parity() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("codex-door-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("codex");
        std::fs::write(
            &codex,
            r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active = None
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"id": mid, "result": {"userAgent": "codex-fake/1.0"}})
    elif method == "model/list":
        send({"id": mid, "result": {"data": [
            {"model": "gpt-5.4", "isDefault": True, "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}, {"reasoningEffort": "xhigh"}]},
            {"model": "gpt-5.4-mini", "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}]}
        ]}})
    elif method == "thread/start":
        send({"id": mid, "result": {"thread": {"id": "thr-parity-1"}, "model": "gpt-5.4", "reasoningEffort": "xhigh"}})
    elif method == "turn/start":
        text = msg["params"]["input"][0]["text"]
        if text == "long work":
            active = "turn-1"
            send({"id": mid, "result": {"turn": {"id": active}}})
        elif text == "boom":
            send({"id": mid, "error": {"code": -32603, "message": "model rejected"}})
    elif method == "turn/interrupt":
        send({"id": mid, "result": {}})
        if active:
            tid = active
            active = None
            # Report status=failed with error message on an intentional interrupt; door must
            # still settle as (failed=false, error=None, LiveStop::Aborted).
            send({"method": "turn/completed", "params": {"threadId": "thr-parity-1", "turn": {"id": tid, "status": "failed", "error": {"message": "interrupted failure"}}}})
"#,
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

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

            // 1. Switching model on open() without thinking must NOT inherit opened_effort=xhigh.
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
                    assert_eq!(ok["model"], "gpt-5.4-mini");
                    assert!(
                        ok.get("thinking").is_none_or(Value::is_null),
                        "model switch on open() must not carry opened_effort: {ok:?}"
                    );
                    break;
                }
            }

            // 2. Ask::Pick rejects unlisted models and unsupported efforts without mutating state.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-bad-model".into(),
                    model: Some("gpt-does-not-exist".into()),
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
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-bad-effort".into(),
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
                    && id == "p-bad-effort"
                {
                    assert_eq!(refused.as_deref(), Some(refusal::SELECTION_UNSUPPORTED));
                    break;
                }
            }

            // 3. Ask::Pick sets thinking, then model switch clears stale thinking.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-set".into(),
                    model: Some("gpt-5.4".into()),
                    thinking: Some("xhigh".into()),
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "p-set"
                {
                    assert_eq!(ok.unwrap()["thinking"], "xhigh");
                    break;
                }
            }
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
                    id: "p-switch".into(),
                    model: Some("gpt-5.4-mini".into()),
                    thinking: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "p-switch"
                {
                    let ok = ok.unwrap();
                    assert_eq!(ok["model"], "gpt-5.4-mini");
                    assert!(ok.get("thinking").is_none_or(Value::is_null));
                    break;
                }
            }

            // 3. Start turn 1, then steer with "boom" whose turn/start returns an RPC error.
            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s1".into(),
                    words: "long work".into(),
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

            ws.send(Message::text(
                serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
                    id: "s2".into(),
                    words: "boom".into(),
                    mode: DoorSayMode::Steer,
                    idle: false,
                    throw: None,
                }))
                .unwrap(),
            ))
            .await
            .unwrap();

            let mut s2_refused = false;
            let mut s1_settled_clean = false;
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                match serde_json::from_str::<PluginFrame>(&text).unwrap() {
                    PluginFrame::Answer {
                        id, ok, refused, ..
                    } if id == "s2" => {
                        assert!(ok.is_none());
                        assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
                        s2_refused = true;
                    }
                    PluginFrame::State { state }
                        if state.settled.iter().any(|s| s.says.iter().any(|x| x == "s1")) =>
                    {
                        let s1 = state
                            .settled
                            .iter()
                            .find(|s| s.says.iter().any(|x| x == "s1"))
                            .unwrap();
                        assert!(!s1.failed, "cancelled turn must settle failed=false");
                        assert!(s1.error.is_none(), "cancelled turn must settle error=None");
                        s1_settled_clean = true;
                    }
                    _ => {}
                }
                if s2_refused && s1_settled_clean {
                    break;
                }
            }
            assert!(s2_refused && s1_settled_clean);

            // 4. Door stays alive after held start_turn error.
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
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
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

        let asked = Asked {
            codex,
            act: "new".into(),
            id: None,
            worktree: false,
            model: Some("gpt-5.4-mini".into()),
            thinking: None,
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            inbox: None,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.clone()),
            rollout: None,
        };
        let _ = keep(asked).await;
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn interrupt_wire_failure_refuses_held_steer_and_exits_cleanly() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("codex-door-int-eof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("codex");
        std::fs::write(
            &codex,
            r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"id": mid, "result": {"userAgent": "codex-fake/1.0"}})
    elif method == "model/list":
        send({"id": mid, "result": {"data": [
            {"model": "gpt-5.4", "isDefault": True, "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}, {"reasoningEffort": "xhigh"}]},
            {"model": "gpt-5.4-mini", "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "medium"}, {"reasoningEffort": "high"}]}
        ]}})
    elif method == "thread/start":
        send({"id": mid, "result": {"thread": {"id": "thr-int-1"}}})
    elif method == "turn/start":
        send({"id": mid, "result": {"turn": {"id": "turn-1"}}})
    elif method == "turn/interrupt":
        # Simulate broken app-server dying mid-interrupt instead of answering.
        sys.exit(1)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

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
                if let PluginFrame::Answer { id, ok, .. } = serde_json::from_str(&text).unwrap()
                    && id == "s1"
                {
                    assert!(ok.is_some());
                    break;
                }
            }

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
                } = serde_json::from_str(&text).unwrap()
                    && id == "s2"
                {
                    assert!(ok.is_none());
                    assert_eq!(refused.as_deref(), Some(refusal::START_FAILED));
                    break;
                }
            }
        });

        let asked = Asked {
            codex,
            act: "new".into(),
            id: None,
            worktree: false,
            model: Some("gpt-5.4".into()),
            thinking: None,
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            inbox: None,
            door: Some(url),
            steery_config: None,
            folder: Some(dir.clone()),
            rollout: None,
        };
        let outcome = keep(asked).await;
        assert!(outcome.is_err(), "broken app-server during turn/interrupt must exit keep()");
        server.await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
