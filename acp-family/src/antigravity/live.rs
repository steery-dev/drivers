//! Antigravity's own door (PROTOCOL.md §4.3): an Antigravity window that started with its
//! server's token ([`super::door`]) takes words (`SendUserCascadeMessage`) and a stop
//! (`CancelCascadeInvocation`) through its language server. Its state stream
//! (`StreamAgentStateUpdates`) says what runs, and the driver sends that as
//! `session/changed`. The server takes a model only together with words, and a turn that the
//! person types goes back to the model in the window's footer, so the door keeps its own
//! model: `pick` is refused.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use steery_driver_common::live_call;
use steery_sdk::wire::harness::{
    self, Holder, HolderStop, LiveCall, LiveEnded, LiveSettled, LiveState, LiveTurn, Model, Said,
    Say, SayMode, SessionChanged, Stop, Stopped,
};
use steery_sdk::{Error, Notifier, method};

use super::door::{self, Window};
use super::{events, models, store::Store};
use crate::turn::drive::now;

/// What a door keeps of the turns and calls it saw: as many as a state carries.
const ENDED: usize = 64;
const SETTLED: usize = 16;
/// What a turn that ended on an error says where the conversation names no error.
const GENERAL: &str = "Antigravity ended the turn on an error";
/// How many say ids a door keeps as Steery's.
const SENT: usize = 64;
/// How long the driver waits before it follows a window again whose stream ended.
const AGAIN: Duration = Duration::from_secs(1);

/// How the window takes words: after the turn that runs, or at its next model call.
const WHEN_IDLE: &str = "MESSAGE_DELIVERY_STRATEGY_WHEN_IDLE";
const NEXT_INVOCATION: &str = "MESSAGE_DELIVERY_STRATEGY_NEXT_INVOCATION";

/// Every door the driver follows, by conversation.
pub struct Live {
    notifier: Notifier,
    doors: Mutex<HashMap<String, Arc<Followed>>>,
    /// Antigravity's models as `models` last listed them, which a window's model is read by.
    listed: Arc<Mutex<Vec<Model>>>,
}

/// One window that shows a conversation, and what its state stream said.
struct Followed {
    id: String,
    window: Window,
    fold: Mutex<Fold>,
    /// The stream ended and the window did not answer again.
    ended: AtomicBool,
}

impl Live {
    pub fn new(notifier: Notifier, listed: Arc<Mutex<Vec<Model>>>) -> Self {
        Self {
            notifier,
            doors: Mutex::default(),
            listed,
        }
    }

    /// The door of conversation `id`: the one followed already, else the window found now,
    /// whose stream the driver then follows. The first message of the stream is the whole
    /// state, so a door answers from what runs as soon as it is found.
    async fn door(self: &Arc<Self>, store: &Store, id: &str) -> Result<Arc<Followed>, String> {
        let Some(id) = super::store::safe_conversation_id(id) else {
            return Err("Antigravity runs no window of this conversation".to_owned());
        };
        if let Some(door) = lock(&self.doors)
            .get(id)
            .filter(|door| !door.ended.load(Ordering::Relaxed))
        {
            return Ok(Arc::clone(door));
        }
        let lock_path = store
            .existing_lock(id)
            .ok_or_else(|| "Antigravity runs no window of this conversation".to_owned())?;
        let window = door::find(&lock_path).await?;
        let mut stream = follow(&window, id).await?;
        let first = tokio::time::timeout(door::WITHIN, stream.next())
            .await
            .map_err(|_| "the Antigravity window sent no state".to_owned())??
            .ok_or("the Antigravity window sent no state")?;
        let mut fold = Fold {
            failures: Some((store.clone(), id.to_owned())),
            ..Fold::default()
        };
        fold.apply(&first, now());
        let found = Arc::new(Followed {
            id: id.to_owned(),
            window,
            fold: Mutex::new(fold),
            ended: AtomicBool::new(false),
        });
        // Two asks that raced keep the first door; the other's stream closes with it.
        let door = Arc::clone(
            lock(&self.doors)
                .entry(id.to_owned())
                .and_modify(|held| {
                    if held.ended.load(Ordering::Relaxed) {
                        *held = Arc::clone(&found);
                    }
                })
                .or_insert_with(|| Arc::clone(&found)),
        );
        if Arc::ptr_eq(&door, &found) {
            let live = Arc::clone(self);
            let followed = Arc::clone(&door);
            tokio::spawn(async move { live.follow(followed, stream).await });
        }
        Ok(door)
    }

    /// `held`: the window's owner, with the turn that runs as its token; none where no
    /// window with a door shows the conversation.
    pub async fn held(self: &Arc<Self>, store: &Store, id: &str) -> Option<Holder> {
        let door = self.door(store, id).await.ok()?;
        let token = door.token();
        Some(Holder::Person {
            door: Some(harness::Door::Keeps),
            stop: HolderStop::Owner(token),
        })
    }

    /// `say`: the words into the window's conversation, named by the say's id so its turn
    /// can be told.
    pub async fn say(self: &Arc<Self>, store: &Store, say: Say) -> Result<Said, Error> {
        let door = self
            .door(store, &say.external_id)
            .await
            .map_err(|why| Error::refused(steery_sdk::refusal::Word::NoDoor, why))?;
        let (running, pending) = {
            let fold = lock(&door.fold);
            (fold.running, fold.pending)
        };
        // Words the window takes "when idle" go in at once where nothing runs.
        let strategy = match say.mode {
            SayMode::Steer if running => NEXT_INVOCATION,
            SayMode::Steer | SayMode::Queue => WHEN_IDLE,
            SayMode::Immediate => {
                if running || pending {
                    return Err(steery_driver_common::outcome::busy(steery_sdk::refusal::BusyHolder::Unknown, "Antigravity runs a turn in this conversation"));
                }
                WHEN_IDLE
            }
        };
        let mut params = json!({
            "cascadeId": say.external_id,
            "items": [{"text": say.words}],
            "deliveryStrategy": strategy,
        });
        if let Some(id) = &say.id {
            params["clientMessageId"] = json!(id);
            lock(&door.fold).sent(id);
        }
        door.window
            .call("SendUserCascadeMessage", &params)
            .await
            .map_err(no_answer)?;
        Ok(Said { took: true })
    }

    /// `stop` of a window's owner: Antigravity cancels the turn that runs, where it is still
    /// the one `held` named, and where a say is named, the one its words went into.
    pub async fn stop(self: &Arc<Self>, store: &Store, stop: &Stop) -> Result<Stopped, Error> {
        let Holder::Person {
            stop: HolderStop::Owner(token),
            ..
        } = &stop.holder
        else {
            return Ok(not_stopped("no Antigravity window with a door holds it"));
        };
        let Ok(door) = self.door(store, &stop.external_id).await else {
            return Ok(not_stopped("the Antigravity window that held it is gone"));
        };
        let (running, says, now) = {
            let fold = lock(&door.fold);
            (fold.running, fold.says.clone(), door.token_of(&fold))
        };
        if !running {
            return Ok(not_stopped("no turn runs in the Antigravity window"));
        }
        if let Some(say) = &stop.say {
            if !says.contains(say) {
                return Err(Error::refused(steery_sdk::refusal::Word::OtherTurn, "the turn that runs did not take these words"));
            }
        } else if token.is_some() && *token != now {
            return Ok(not_stopped("the turn it named ended; another runs"));
        }
        door.window
            .call(
                "CancelCascadeInvocation",
                &json!({"cascadeId": stop.external_id}),
            )
            .await
            .map_err(no_answer)?;
        Ok(Stopped {
            stopped: true,
            proof: Some(format!(
                "Antigravity (pid {}) cancelled the turn",
                door.window.pid
            )),
        })
    }

    /// Read the door's state stream until its window closes, and send each new state.
    async fn follow(self: Arc<Self>, door: Arc<Followed>, mut stream: door::Stream) {
        let mut last = None;
        loop {
            let state = lock(&door.fold).state(&lock(&self.listed));
            if last.as_ref() != Some(&state) {
                self.changed(&door.id, state.clone());
                last = Some(state);
            }
            match stream.next().await {
                Ok(Some(message)) => lock(&door.fold).apply(&message, now()),
                // The stream ended: follow the window again while it answers.
                Ok(None) | Err(_) => {
                    tokio::time::sleep(AGAIN).await;
                    match follow(&door.window, &door.id).await {
                        Ok(again) => stream = again,
                        Err(_) => break,
                    }
                }
            }
        }
        door.ended.store(true, Ordering::Relaxed);
        let mut doors = lock(&self.doors);
        if doors
            .get(&door.id)
            .is_some_and(|held| Arc::ptr_eq(held, &door))
        {
            doors.remove(&door.id);
        }
        drop(doors);
        // The window closed: nothing it ran is known to run.
        if last.is_some() {
            self.changed(&door.id, LiveState::default());
        }
    }

    fn changed(&self, id: &str, state: LiveState) {
        let changed = SessionChanged {
            external_id: id.to_owned(),
            state,
        };
        if let Ok(params) = serde_json::to_value(changed) {
            self.notifier.notify(method::SESSION_CHANGED, params);
        }
    }
}

impl Followed {
    /// The token of the turn that runs: the window and when the turn began.
    fn token(&self) -> Option<String> {
        self.token_of(&lock(&self.fold))
    }

    fn token_of(&self, fold: &Fold) -> Option<String> {
        let began = fold.began?;
        Some(format!("{}:{}:{began}", self.window.pid, self.window.port))
    }
}

/// The state stream of conversation `id` in `window`.
async fn follow(window: &Window, id: &str) -> Result<door::Stream, String> {
    window
        .stream(
            "StreamAgentStateUpdates",
            &json!({
                "conversationId": id,
                "subscriberId": format!("steery-{}", std::process::id()),
            }),
        )
        .await
}

struct WaitingDialog {
    key: String,
    index: Option<u64>,
    dialog: steery_sdk::wire::harness::Dialog,
}

/// What the state stream said of the conversation.
#[derive(Default)]
struct Fold {
    /// The say ids Steery sent and no turn took yet, newest last.
    sent: VecDeque<String>,
    /// Whether a turn runs, when it began, and the says it took.
    running: bool,
    began: Option<u64>,
    says: Vec<String>,
    /// When the newest turn the stream named began, and when the last turn ended.
    turn_start: Option<u64>,
    closed_at: u64,
    /// The turn ended on an error.
    error: Option<String>,
    /// Where the conversation's newest turn says why it failed ([`Store::failure`]).
    failures: Option<(Store, String)>,
    pending: bool,
    calls: Vec<LiveCall>,
    ended: VecDeque<LiveEnded>,
    waiting: Vec<WaitingDialog>,
    settled: VecDeque<LiveSettled>,
    /// The model the window runs, as Antigravity names it at its level (`gemini-4-neon-high`).
    model: Option<String>,
    context_left: Option<f64>,
}

impl Fold {
    fn sent(&mut self, id: &str) {
        self.sent.push_back(id.to_owned());
        if self.sent.len() > SENT {
            self.sent.pop_front();
        }
    }

    /// One message of the stream: the whole state first, then what changed.
    fn apply(&mut self, message: &Value, at: u64) {
        let Some(update) = message.get("update") else {
            return;
        };
        if let Some(start) = update
            .pointer("/turnsUpdate/turns")
            .and_then(Value::as_array)
            .and_then(|turns| turns.last())
            .and_then(|turn| text(turn, "startTime"))
            .and_then(events::millis)
        {
            self.turn_start = Some(start);
        }
        let metadata = update.get("executorMetadata").into_iter().chain(
            update
                .pointer("/executorMetadatasUpdate/executorMetadatas")
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        );
        for metadata in metadata {
            if let Some(model) = metadata
                .pointer("/cascadeConfig/plannerConfig/modelName")
                .and_then(Value::as_str)
            {
                self.model = Some(model.to_owned());
            }
            if text(metadata, "terminationReason") == Some("EXECUTOR_TERMINATION_REASON_ERROR") {
                self.error = Some(GENERAL.to_owned());
            }
        }
        if let Some(usage) = update.get("contextWindowUsage") {
            let used = usage.get("estimatedTokensUsed").and_then(Value::as_f64);
            let most = usage.get("maxContextTokens").and_then(Value::as_f64);
            if let (Some(used), Some(most)) = (used, most)
                && most > 0.0
            {
                self.context_left = Some((1.0 - used / most).clamp(0.0, 1.0));
            }
        }
        if let Some(pending) = update.get("pendingAgentMessagesUpdate") {
            self.pending = pending
                .get("totalLength")
                .and_then(Value::as_u64)
                .is_some_and(|waiting| waiting > 0);
        }
        // A turn that runs as the door opens began when the stream says it did.
        // Process steps before closing on IDLE so final `userInput` / completed calls settle
        // while stale waiting steps never repopulate `waiting` after `close(at)`.
        let is_idle = match text(update, "status") {
            Some("CASCADE_RUN_STATUS_IDLE") => {
                self.running = false;
                true
            }
            Some(
                "CASCADE_RUN_STATUS_RUNNING"
                | "CASCADE_RUN_STATUS_BUSY"
                | "CASCADE_RUN_STATUS_CANCELING",
            ) => {
                self.running = true;
                let start = self.turn_start.filter(|start| *start > self.closed_at);
                self.began.get_or_insert(start.unwrap_or(at));
                false
            }
            _ => false,
        };
        if let Some(steps_update) = update.pointer("/mainTrajectoryUpdate/stepsUpdate") {
            let steps = steps_update
                .get("steps")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let indices = steps_update
                .get("indices")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            for (pos, step) in steps.iter().enumerate() {
                let step_index = step_index_at(indices, pos);
                self.step(step, step_index, at);
            }
        }
        if is_idle {
            self.close(at);
        }
    }

    /// One step of the conversation: words that went in, a waiting prompt/confirmation, or a
    /// tool call.
    fn step(&mut self, step: &Value, step_index: Option<u64>, at: u64) {
        if let Some(say) = step
            .pointer("/userInput/clientMessageId")
            .and_then(Value::as_str)
            && let Some(index) = self.sent.iter().position(|sent| sent == say)
        {
            self.sent.remove(index);
            self.says.push(say.to_owned());
        }
        let status = text(step, "status");
        let wait_key = step
            .pointer("/metadata/toolCall/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .or_else(|| text(step, "stepId").filter(|id| !id.is_empty()))
            .or_else(|| text(step, "id").filter(|id| !id.is_empty()))
            .map(str::to_owned)
            .or_else(|| step_index.map(|index| format!("index:{index}")))
            .or_else(|| {
                text(step, "type")
                    .filter(|kind| !kind.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "step".to_owned());
        let matches_waiting = |entry: &WaitingDialog| {
            entry.key == wait_key || (step_index.is_some() && entry.index == step_index)
        };
        if status == Some("CORTEX_STEP_STATUS_WAITING") {
            if self.running && !self.waiting.iter().any(&matches_waiting) {
                let since = step
                    .pointer("/metadata/createdAt")
                    .and_then(Value::as_str)
                    .and_then(events::millis)
                    .unwrap_or(at);
                let tool_call = step.pointer("/metadata/toolCall");
                let tool_name = tool_call.and_then(|call| text(call, "name"));
                let step_type = text(step, "type").unwrap_or_default();
                let is_input = tool_name.is_some_and(|name| {
                    let lower = name.to_ascii_lowercase();
                    lower.contains("ask_question") || lower.contains("user_input")
                }) || {
                    let upper = step_type.to_ascii_uppercase();
                    upper.contains("ASK") || upper.contains("INPUT") || upper.contains("QUESTION")
                };
                let (kind, title) = if is_input {
                    (
                        steery_sdk::wire::harness::DialogKind::Input,
                        "Input needed".to_owned(),
                    )
                } else if let Some(name) = tool_name.filter(|name| !name.is_empty()) {
                    let input = tool_call.map(parse_arguments_json).unwrap_or(Value::Null);
                    let parsed = events::call(&wait_key, name, input);
                    (
                        steery_sdk::wire::harness::DialogKind::Confirm,
                        format!("Allow {}?", parsed.tool),
                    )
                } else {
                    (
                        steery_sdk::wire::harness::DialogKind::Confirm,
                        "Approval needed".to_owned(),
                    )
                };
                self.waiting.push(WaitingDialog {
                    key: wait_key,
                    index: step_index,
                    dialog: steery_sdk::wire::harness::Dialog { kind, title, since },
                });
            }
        } else {
            self.waiting.retain(|entry| !matches_waiting(entry));
        }
        let Some(call) = step.pointer("/metadata/toolCall") else {
            return;
        };
        let Some(id) = text(call, "id") else {
            return;
        };
        let running = matches!(
            status,
            Some(
                "CORTEX_STEP_STATUS_PENDING"
                    | "CORTEX_STEP_STATUS_RUNNING"
                    | "CORTEX_STEP_STATUS_WAITING"
            )
        );
        let known = self.calls.iter().position(|call| call.id == id);
        match (running, known) {
            (true, None) if self.running => {
                let input = parse_arguments_json(call);
                let since = step
                    .pointer("/metadata/createdAt")
                    .and_then(Value::as_str)
                    .and_then(events::millis)
                    .unwrap_or(at);
                let parsed = events::call(id, text(call, "name").unwrap_or_default(), input);
                let detail = live_call::extract_detail(&parsed.tool, &parsed.input);
                let about = live_call::extract_about(
                    &parsed.tool,
                    &parsed.input,
                    None,
                    detail.as_deref(),
                );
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
            }
            (false, Some(index)) => {
                let call = self.calls.remove(index);
                let ended = step
                    .pointer("/metadata/completedAt")
                    .and_then(Value::as_str)
                    .and_then(events::millis)
                    .unwrap_or(at);
                self.end(call.id, ended);
            }
            _ => {}
        }
    }

    fn end(&mut self, id: String, at: u64) {
        self.ended.push_back(LiveEnded { id, at });
        if self.ended.len() > ENDED {
            self.ended.pop_front();
        }
    }

    /// The turn that ran ended at `at`: the turn Steery's words began settles.
    fn close(&mut self, at: u64) {
        for call in std::mem::take(&mut self.calls) {
            self.end(call.id, at);
        }
        self.waiting.clear();
        // The stream says only that an error ended the turn; the conversation says which.
        let error = self.error.take().map(|general| {
            self.failures
                .as_ref()
                .and_then(|(store, id)| store.failure(id))
                .map_or(general, |failure| failure.line)
        });
        let says = std::mem::take(&mut self.says);
        self.closed_at = at;
        if let Some(began_at) = self.began.take()
            && !says.is_empty()
        {
            self.settled.push_back(LiveSettled {
                began_at,
                at,
                says,
                failed: error.is_some(),
                error,
            });
            if self.settled.len() > SETTLED {
                self.settled.pop_front();
            }
        }
    }

    /// What the stream said, the window's model said as listed ([`models::said`]).
    fn state(&self, listed: &[Model]) -> LiveState {
        let (model, thinking) = models::said(listed, self.model.as_deref());
        LiveState {
            turn: self.began.map(|began_at| LiveTurn {
                began_at,
                says: self.says.clone(),
            }),
            idle: Some(!self.running),
            pending: Some(self.pending),
            // Antigravity's server does not say what the person's editor holds.
            typing: None,
            compacting: false,
            retrying: false,
            retry: None,
            jobs: 0,
            model,
            thinking,
            context_left: self.context_left,
            calls: self.calls.clone(),
            ended: self.ended.iter().cloned().collect(),
            dialog: self
                .running
                .then(|| self.waiting.first().map(|entry| entry.dialog.clone()))
                .flatten(),
            settled: self.settled.iter().cloned().collect(),
            account: None,
            vendor_model: None,
            statuses: Vec::new(),
        }
    }
}

fn step_index_at(indices: Option<&[Value]>, pos: usize) -> Option<u64> {
    let value = indices?.get(pos)?;
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|raw| raw.parse::<u64>().ok()))
}

fn parse_arguments_json(call: &Value) -> Value {
    text(call, "argumentsJson")
        .and_then(|input| serde_json::from_str(input).ok())
        .unwrap_or(Value::Null)
}

fn not_stopped(why: &str) -> Stopped {
    Stopped {
        stopped: false,
        proof: Some(why.to_owned()),
    }
}

fn no_answer(why: String) -> Error {
    Error::refused(steery_sdk::refusal::Word::NoAnswer, why)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window runs `gemini-4-neon-high`: Steery reads it as `gemini-4-neon` at `high`, and
    /// before the driver has a list it reads no model at all, never the joined name.
    #[test]
    fn a_window_says_its_model_as_listed_or_not_at_all() {
        let fold = Fold {
            model: Some("gemini-4-neon-high".into()),
            ..Fold::default()
        };
        let neon: Model = serde_json::from_value(json!({
            "model": "gemini-4-neon",
            "thinking": ["low", "medium", "high", "xhigh"],
        }))
        .unwrap();
        let listed = fold.state(&[neon]);
        assert_eq!(listed.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(listed.thinking.as_deref(), Some("high"));
        let unlisted = fold.state(&[]);
        assert_eq!((unlisted.model, unlisted.thinking), (None, None));
    }

    #[test]
    fn waiting_step_reports_live_dialog_and_clears_on_progress_or_idle() {
        let mut fold = Fold::default();
        fold.apply(
            &json!({
                "update": {
                    "status": "CASCADE_RUN_STATUS_RUNNING",
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "steps": [{
                                "status": "CORTEX_STEP_STATUS_WAITING",
                                "metadata": {
                                    "toolCall": {
                                        "id": "tc-1",
                                        "name": "run_command",
                                        "argumentsJson": "{\"CommandLine\":\"rm -rf tmp\"}"
                                    }
                                }
                            }]
                        }
                    }
                }
            }),
            1_000,
        );
        let waiting = fold.state(&[]);
        let dialog = waiting.dialog.expect("waiting tool call sets LiveState.dialog");
        assert_eq!(dialog.kind, steery_sdk::wire::harness::DialogKind::Confirm);
        assert_eq!(dialog.title, "Allow run_command?");
        assert_eq!(dialog.since, 1_000);
        assert_eq!(waiting.calls.len(), 1, "waiting tool call stays active");

        // Moving to RUNNING clears dialog while keeping the tool call running.
        fold.apply(
            &json!({
                "update": {
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "steps": [{
                                "status": "CORTEX_STEP_STATUS_RUNNING",
                                "metadata": {
                                    "toolCall": { "id": "tc-1", "name": "run_command" }
                                }
                            }]
                        }
                    }
                }
            }),
            1_500,
        );
        let running = fold.state(&[]);
        assert!(running.dialog.is_none());
        assert_eq!(running.calls.len(), 1);

        // Input-question waiting step reports DialogKind::Input, cleared on IDLE.
        fold.apply(
            &json!({
                "update": {
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "steps": [{
                                "stepId": "ask-1",
                                "type": "CORTEX_STEP_TYPE_ASK_USER",
                                "status": "CORTEX_STEP_STATUS_WAITING"
                            }]
                        }
                    }
                }
            }),
            2_000,
        );
        let asking = fold.state(&[]);
        assert_eq!(
            asking.dialog.as_ref().map(|d| d.kind),
            Some(steery_sdk::wire::harness::DialogKind::Input)
        );
        fold.apply(
            &json!({ "update": { "status": "CASCADE_RUN_STATUS_IDLE" } }),
            2_500,
        );
        assert!(fold.state(&[]).dialog.is_none());
    }

    #[test]
    fn idle_snapshot_with_waiting_step_never_emits_zombie_dialog_or_calls() {
        let mut fold = Fold::default();
        // Initial IDLE snapshot containing a historical WAITING step must not populate dialog/calls.
        fold.apply(
            &json!({
                "update": {
                    "status": "CASCADE_RUN_STATUS_IDLE",
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [12],
                            "steps": [{
                                "status": "CORTEX_STEP_STATUS_WAITING",
                                "metadata": {
                                    "toolCall": {
                                        "id": "tc-stale",
                                        "name": "run_command",
                                        "argumentsJson": "{\"CommandLine\":\"ls\"}"
                                    }
                                }
                            }]
                        }
                    }
                }
            }),
            1_000,
        );
        let idle = fold.state(&[]);
        assert_eq!(idle.idle, Some(true));
        assert!(idle.dialog.is_none(), "idle snapshot must not emit zombie dialog");
        assert!(idle.calls.is_empty(), "idle snapshot must not emit active calls");
        assert!(idle.ended.is_empty(), "idle snapshot must not fabricate ended calls");

        // Follow-up statusless delta while still idle also must not resurrect a dialog.
        fold.apply(
            &json!({
                "update": {
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [13],
                            "steps": [{
                                "status": "CORTEX_STEP_STATUS_WAITING",
                                "type": "CORTEX_STEP_TYPE_ASK_USER"
                            }]
                        }
                    }
                }
            }),
            1_200,
        );
        assert!(fold.state(&[]).dialog.is_none());

        // Transitioning RUNNING -> IDLE in a frame carrying userInput + stale WAITING settles says
        // and clears dialog.
        fold.sent("say-1");
        fold.apply(
            &json!({
                "update": {
                    "status": "CASCADE_RUN_STATUS_RUNNING",
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [14],
                            "steps": [{
                                "status": "CORTEX_STEP_STATUS_WAITING",
                                "type": "CORTEX_STEP_TYPE_ASK_USER"
                            }]
                        }
                    }
                }
            }),
            2_000,
        );
        assert!(fold.state(&[]).dialog.is_some());

        fold.apply(
            &json!({
                "update": {
                    "status": "CASCADE_RUN_STATUS_IDLE",
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [14, 15],
                            "steps": [
                                {
                                    "status": "CORTEX_STEP_STATUS_WAITING",
                                    "type": "CORTEX_STEP_TYPE_ASK_USER"
                                },
                                {
                                    "userInput": { "clientMessageId": "say-1" },
                                    "status": "CORTEX_STEP_STATUS_DONE"
                                }
                            ]
                        }
                    }
                }
            }),
            2_500,
        );
        let settled = fold.state(&[]);
        assert_eq!(settled.idle, Some(true));
        assert!(settled.dialog.is_none());
        assert_eq!(settled.settled.len(), 1);
        assert_eq!(settled.settled[0].says, vec!["say-1"]);
    }

    #[test]
    fn call_mcp_tool_waiting_dialog_parses_arguments_json_for_mcp_title() {
        let mut fold = Fold::default();
        fold.apply(
            &json!({
                "update": {
                    "status": "CASCADE_RUN_STATUS_RUNNING",
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [4],
                            "steps": [{
                                "status": "CORTEX_STEP_STATUS_WAITING",
                                "metadata": {
                                    "toolCall": {
                                        "id": "tc-mcp-1",
                                        "name": "call_mcp_tool",
                                        "argumentsJson": "{\"ServerName\":\"github\",\"ToolName\":\"create_issue\",\"Arguments\":{\"title\":\"hi\"}}"
                                    }
                                }
                            }]
                        }
                    }
                }
            }),
            3_000,
        );
        let dialog = fold.state(&[]).dialog.expect("MCP waiting dialog present");
        assert_eq!(dialog.kind, steery_sdk::wire::harness::DialogKind::Confirm);
        assert_eq!(dialog.title, "Allow mcp__github__create_issue?");
    }

    #[test]
    fn steps_update_indices_key_and_clear_unnamed_waiting_steps_without_orphans() {
        let mut fold = Fold::default();
        // Two unnamed waiting steps at distinct indices must not collide on type.
        fold.apply(
            &json!({
                "update": {
                    "status": "CASCADE_RUN_STATUS_RUNNING",
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [10, 11],
                            "steps": [
                                {
                                    "type": "CORTEX_STEP_TYPE_ASK_USER",
                                    "status": "CORTEX_STEP_STATUS_WAITING"
                                },
                                {
                                    "type": "CORTEX_STEP_TYPE_CONFIRM",
                                    "status": "CORTEX_STEP_STATUS_WAITING"
                                }
                            ]
                        }
                    }
                }
            }),
            4_000,
        );
        assert_eq!(fold.waiting.len(), 2);
        assert_eq!(
            fold.state(&[]).dialog.as_ref().map(|d| d.kind),
            Some(steery_sdk::wire::harness::DialogKind::Input)
        );

        // Delta updating index 10 to DONE without repeating `type` clears index 10 and advances to 11.
        fold.apply(
            &json!({
                "update": {
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": [10],
                            "steps": [{ "status": "CORTEX_STEP_STATUS_DONE" }]
                        }
                    }
                }
            }),
            4_200,
        );
        assert_eq!(fold.waiting.len(), 1);
        assert_eq!(
            fold.state(&[]).dialog.as_ref().map(|d| d.title.as_str()),
            Some("Approval needed")
        );

        // Delta updating index 11 to DONE clears the remaining dialog cleanly.
        fold.apply(
            &json!({
                "update": {
                    "mainTrajectoryUpdate": {
                        "stepsUpdate": {
                            "indices": ["11"],
                            "steps": [{ "status": "CORTEX_STEP_STATUS_DONE" }]
                        }
                    }
                }
            }),
            4_400,
        );
        assert!(fold.waiting.is_empty());
        assert!(fold.state(&[]).dialog.is_none());
    }
}
