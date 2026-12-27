//! The turn mode of the family's drivers, run as the runtime runs it: the driver's own binary
//! at `turn`, words on its standard input, a harness's ACP server of its own (a script here,
//! which acts as the harness is measured to act) and an inbox beside it that more words are
//! told on while it runs.
//!
//! Antigravity 1.5.21 takes a second `session/prompt` while one runs, answers the first at
//! once and the second when the turn ends (measured against `agy acp` on 2026-12-01), so words
//! told on its inbox are heard at once and the runtime has no cause to stop the turn. A
//! harness that refuses a second prompt (`-32602`, "session already has active run")
//! has them wait for the run to end, and a turn that was cancelled meanwhile puts nothing
//! more into its session: on 2026-12-01 the words of an answer went in as a prompt straight
//! after the cancel, into a session that was being stopped to receive them.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

/// A harness's ACP server that acts as `FAKE_MODE` says, and keeps what it was asked in the
/// file `FAKE_LOG`, one JSON line each.
///
/// - `folds`: Antigravity's. The first prompt runs until a second comes; the second is folded
///   into the run, which answers the first prompt at once and the second after a moment.
/// - `refuses`: A prompt runs until the turn is cancelled, which it answers
///   `cancelled`; a prompt that comes while one runs is refused. One that comes after is
///   answered.
/// - `quota`: Antigravity's at a quota (1.5.22, 2026-12-02). Every prompt is answered
///   `end_turn` at once, its only message the line the person reads after a `⚠`.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

log = open(os.environ["FAKE_LOG"], "a")
mode = os.environ["FAKE_MODE"]
open_prompts = []
cancelled = False


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def note(what):
    log.write(json.dumps(what) + "\n")
    log.flush()


for line in sys.stdin:
    message = json.loads(line)
    method, id = message.get("method"), message.get("id")
    if method == "initialize":
        features = {} if mode == "no-fork" else {"sessionCapabilities": {"fork": {}}}
        send({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": features}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": id, "result": {"sessionId": "sess-1"}})
    elif method == "session/fork":
        assert message["params"]["sessionId"] == "parent"
        child = "parent" if mode == "same-id" else "child"
        send({"jsonrpc": "2.0", "id": id, "result": {"sessionId": child}})
    elif method == "session/prompt":
        note({"prompt": message["params"]["prompt"][0]["text"], "cancelled": cancelled,
              "session": message["params"]["sessionId"]})
        if mode == "quota":
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1",
                  "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
                  "text": "\n\u26a0 Individual quota reached. Resets in 3h10m24s.\n"}}}})
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
        elif mode == "folds":
            open_prompts.append(id)
            if len(open_prompts) == 2:
                send({"jsonrpc": "2.0", "id": open_prompts[0], "result": {"stopReason": "end_turn"}})
                time.sleep(0.5)
                send({"jsonrpc": "2.0", "id": open_prompts[1],
                      "result": {"stopReason": "end_turn", "usage": {"totalTokens": 1}}})
        elif open_prompts:
            send({"jsonrpc": "2.0", "id": id,
                  "error": {"code": -32602, "message": "session already has active run"}})
        elif cancelled:
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
        else:
            open_prompts.append(id)
    elif method == "session/cancel":
        cancelled = True
        note({"cancel": True})
        for id in open_prompts:
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "cancelled"}})
        open_prompts = []
"#;

/// A turn of `driver` (its binary's name) in a folder of its own.
struct Turn {
    child: Child,
    inbox: PathBuf,
    log: PathBuf,
    root: PathBuf,
}

impl Turn {
    fn start(driver: &str, mode: &str, name: &str) -> Self {
        let turn = Self::spawn(driver, mode, name, &["new"], &[]);
        // Its inbox is bound once the session is named and the first words are in.
        until(|| turn.inbox.exists() && turn.asked().len() == 1);
        turn
    }

    /// The turn, its first words written; `args` go after the rest.
    fn spawn(driver: &str, mode: &str, name: &str, act: &[&str], args: &[&str]) -> Self {
        let root = std::env::temp_dir().join(format!("steery-turn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("harness");
        std::fs::write(&binary, FAKE).unwrap();
        std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let (inbox, log) = (root.join("inbox"), root.join("log"));
        let mut child = Command::new(bin(driver))
            .args(["turn", "--binary"])
            .arg(&binary)
            .args(act)
            .arg("--inbox")
            .arg(&inbox)
            .args(args)
            .current_dir(&root)
            .env("HOME", &root)
            .env("FAKE_MODE", mode)
            .env("FAKE_LOG", &log)
            .env_remove("STEERY_STARTED")
            .env_remove("STEERY_ISOLATED_MCP_CONFIG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"the first words")
            .unwrap();
        Self {
            child,
            inbox,
            log,
            root,
        }
    }

    /// What the harness was asked, in order.
    fn asked(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The prompts the harness was asked, as their words.
    fn prompts(&self) -> Vec<String> {
        self.asked()
            .iter()
            .filter_map(|asked| asked.get("prompt")?.as_str().map(str::to_owned))
            .collect()
    }

    /// Tell the turn `words` on its inbox; the caller's stream, its words written.
    fn tell(&self, words: &str) -> UnixStream {
        let mut stream = UnixStream::connect(&self.inbox).unwrap();
        stream.write_all(words.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        stream
    }

    /// Wait for the turn to end; its exit status, and what it wrote on standard output.
    fn ended(mut self) -> (std::process::ExitStatus, Vec<serde_json::Value>) {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < WAIT, "the turn did not end");
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut out = String::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let lines = out
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let _ = std::fs::remove_dir_all(&self.root);
        (status, lines)
    }
}

/// The driver's binary of this crate.
fn bin(driver: &str) -> &'static Path {
    Path::new(match driver {
        "antigravity" => env!("CARGO_BIN_EXE_steery-driver-antigravity"),
        "gemini" => env!("CARGO_BIN_EXE_steery-driver-gemini"),
        other => panic!("no binary of {other}"),
    })
}

fn until(mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < WAIT, "it did not come to be");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The one line a caller of the inbox hears, within `within`.
fn heard(stream: UnixStream, within: Duration) -> String {
    stream.set_read_timeout(Some(within)).unwrap();
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("the inbox said nothing in time");
    line.trim().to_owned()
}

#[test]
fn antigravity_hears_words_told_mid_turn_while_its_first_prompt_runs() {
    let turn = Turn::start("antigravity", "folds", "folds");
    // While the driven ACP turn runs, it holds a shared flock on steery/running/<id>.lock so
    // sessions/read knows the conversation and its sub-agents are live without a presence lock.
    let lock_path = turn
        .root
        .join(".gemini/antigravity-cli/steery/running/sess-1.lock");
    let probe = std::fs::File::open(&lock_path).expect("the driven turn created its liveness lock");
    assert!(
        lock_held_shared(&probe),
        "the driven turn holds its liveness lock while its prompt runs"
    );
    // The first prompt runs until another comes, so a turn that held these words until it
    // ended would never answer, and the runtime would stop it to put them in.
    let said = heard(turn.tell("and also this"), Duration::from_secs(5));
    assert_eq!(said, "heard");
    // The inbox acknowledges the pipe write before the ACP peer records it.
    until(|| turn.prompts().len() >= 2);
    assert_eq!(
        turn.prompts(),
        ["the first words", "and also this"],
        "the words went in as a second prompt, whole"
    );
    // Told words never cancel what runs: a second prompt folds into the run (measured against
    // `agy acp` 1.5.21 with a 40 s shell loop: the loop ran to its end). The tool that
    // ended "terminated" on 2026-12-01 was cut by the `session/cancel` of a forced stop.
    assert!(
        !turn
            .asked()
            .iter()
            .any(|asked| asked.get("cancel").is_some()),
        "the turn cancelled nothing"
    );
    let (status, lines) = turn.ended();
    assert!(status.success(), "the turn ended well: {status}");
    assert!(
        !lock_held_shared(&probe),
        "the driven turn released its liveness lock once it closed"
    );
    let answers: Vec<_> = lines
        .iter()
        .filter(|line| line.get("method").is_none())
        .filter_map(|line| line.pointer("/result/stopReason"))
        .collect();
    assert_eq!(
        answers,
        ["end_turn", "end_turn"],
        "both prompts were answered"
    );

    let fork = |mode: &str| Turn::spawn("antigravity", mode, mode, &["fork", "parent"], &[]);
    let child = fork("folds");
    until(|| child.inbox.exists() && !child.asked().is_empty());
    assert_eq!(child.asked()[0]["session"], "child");
    assert_eq!(heard(child.tell("one more"), Duration::from_secs(5)), "heard");
    assert!(child.ended().0.success());
    for mode in ["same-id", "no-fork"] {
        let mut refused = fork(mode);
        until(|| refused.child.try_wait().unwrap().is_some() || !refused.prompts().is_empty());
        assert!(refused.prompts().is_empty(), "{mode}");
        assert!(!refused.ended().0.success(), "{mode}");
    }
}

#[test]
fn a_cancelled_turn_puts_no_told_words_into_its_session() {
    let turn = Turn::start("gemini", "refuses", "cancelled");
    // Gemini refuses a second prompt while one runs: the words wait for its end, and their
    // caller is told once they went in, or why not.
    let caller = turn.tell("an answer that waits");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        turn.prompts(),
        ["the first words"],
        "nothing goes in beside a run"
    );
    let pid = turn.child.id().to_string();
    let signalled = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(signalled.success());
    // The turn cancels its harness's run, which ends as cancelled: the words that waited
    // have nothing to go into.
    let said = heard(caller, Duration::from_secs(10));
    assert_eq!(said, "the turn is ending");
    until(|| {
        turn.asked()
            .iter()
            .any(|asked| asked.get("cancel").is_some())
    });
    // Given the turn a moment to do what it must not.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        turn.prompts(),
        ["the first words"],
        "no prompt was sent after the cancel"
    );
    let (_, lines) = turn.ended();
    assert!(
        lines
            .iter()
            .filter(|line| line.get("method").is_none())
            .any(|line| line.pointer("/result/stopReason") == Some(&"cancelled".into())),
        "the run ended as cancelled"
    );
}

#[test]
fn antigravity_ends_a_turn_failed_on_a_quota_it_says_only_in_words() {
    // The hook keeps the document of the turn's end beside the turn, and gives no words.
    let name = "quota";
    let ended =
        std::env::temp_dir().join(format!("steery-turn-{name}-{}.json", std::process::id()));
    let hook = format!("sh -c 'cat > {}' --", ended.display());
    let turn = Turn::spawn("antigravity", "quota", name, &["new"], &["--hook", &hook]);
    let (status, lines) = turn.ended();
    assert!(status.success(), "the turn ended well: {status}");
    // Right after the harness's `end_turn`, the turn's own line says the turn failed, with
    // the harness's words: the runtime reads it as the turn's end.
    let answered = lines
        .iter()
        .position(|line| line.pointer("/result/stopReason") == Some(&"end_turn".into()))
        .expect("the harness answered the prompt");
    assert_eq!(
        lines.get(answered + 1),
        Some(&serde_json::json!({"failed": "Individual quota reached. Resets in 3h10m24s."}))
    );
    // Steery's hook hears that the turn failed, so it asks the session for no report.
    let document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&ended).unwrap()).unwrap();
    assert_eq!(
        document["error"],
        "Individual quota reached. Resets in 3h10m24s."
    );
    let _ = std::fs::remove_file(&ended);
}

#[cfg(unix)]
fn lock_held_shared(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    unsafe {
        if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
            libc::flock(fd, libc::LOCK_UN);
            false
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
        }
    }
}

/// Fake ACP server with Antigravity-shaped `configOptions` (model + thought_level), immediate
/// mid-turn prompt folding, and silent `⚠` `end_turn` quota failures.
const FAKE_DOOR: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

log = open(os.environ["FAKE_LOG"], "a")
model = "gemini-4-neon"
thinking = "high"
open_prompts = []

LEVELS = {
    "gemini-4-neon": ["low", "medium", "high", "xhigh"],
    "gemini-4-carbon": ["low", "medium", "high"],
    "gemini-pro-orchestrator-neon": [],
}

def config_options():
    opts = [{
        "id": "model",
        "name": "Model",
        "type": "select",
        "currentValue": model,
        "options": [{"value": m, "name": m} for m in LEVELS],
    }]
    levels = LEVELS.get(model, [])
    if levels:
        opts.append({
            "id": "thought_level",
            "name": "Thinking Level",
            "type": "select",
            "currentValue": thinking if thinking in levels else levels[0],
            "options": [{"value": l, "name": l} for l in levels],
        })
    return opts

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

def note(what):
    log.write(json.dumps(what) + "\n")
    log.flush()

for line in sys.stdin:
    message = json.loads(line)
    method, id = message.get("method"), message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": id, "result": {
            "sessionId": "sess-door-1",
            "models": {
                "currentModelId": f"{model}-{thinking}",
                "availableModels": [{"modelId": "gemini-4-neon-high"}, {"modelId": "gemini-4-carbon-medium"}],
            },
            "configOptions": config_options(),
        }})
    elif method == "session/set_config_option":
        cid = message["params"]["configId"]
        val = message["params"]["value"]
        note({"pick": cid, "value": val})
        if cid == "model":
            model = val
            levels = LEVELS.get(model, [])
            if levels and thinking not in levels:
                thinking = levels[0]
        elif cid == "thought_level":
            thinking = val
        send({"jsonrpc": "2.0", "id": id, "result": {"configOptions": config_options()}})
    elif method == "session/prompt":
        text = message["params"]["prompt"][0]["text"]
        note({"prompt": text})
        if text == "quota":
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-door-1",
                  "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
                  "text": "\n\u26a0 Individual quota reached. Resets in 3h10m24s.\n"}}}})
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
        elif text == "mid-turn steer":
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
        else:
            open_prompts.append(id)
    elif method == "session/cancel":
        note({"cancel": True})
        for pid in open_prompts:
            send({"jsonrpc": "2.0", "id": pid, "result": {"stopReason": "cancelled"}})
        open_prompts = []
"#;

#[tokio::test]
async fn antigravity_kept_door_handles_config_options_mid_turn_steer_and_quota_failure() {
    use futures_util::{SinkExt, StreamExt};
    use steery_sdk::wire::door::{Ask, DoorSayMode, PluginFrame, RuntimeFrame};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let root = std::env::temp_dir().join(format!("steery-antigravity-door-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let binary = root.join("harness");
    let log = root.join("log");
    std::fs::write(&binary, FAKE_DOOR).unwrap();
    std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("ws://{addr}/door");

    let mut child = Command::new(bin("antigravity"))
        .args(["turn", "--binary"])
        .arg(&binary)
        .args([
            "new",
            "--model",
            "gemini-4-neon",
            "--thinking",
            "medium",
            "--door",
            &url,
        ])
        .current_dir(&root)
        .env("HOME", &root)
        .env("FAKE_LOG", &log)
        .env_remove("STEERY_STARTED")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("kept turn dials door")
        .unwrap();
    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

    // 1. Hello carries base model & thinking set by open() via configOptions, never joined modelId.
    let first = tokio::time::timeout(WAIT, ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let hello: PluginFrame = serde_json::from_str(first.to_text().unwrap()).unwrap();
    let PluginFrame::Hello {
        harness,
        session_id,
        state,
        ..
    } = hello
    else {
        panic!("expected Hello, got {hello:?}");
    };
    assert_eq!(harness, "antigravity");
    assert_eq!(session_id, "sess-door-1");
    let state = state.expect("initial LiveState present");
    assert_eq!(state.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(state.thinking.as_deref(), Some("medium"));
    assert_eq!(state.idle, Some(true));

    let welcome = serde_json::to_string(&RuntimeFrame::Welcome {
        door: steery_sdk::wire::door::DOOR,
        entries: None,
        live: false,
        program_status: true,
        dialog: false,
        call_details: true,
    })
    .unwrap();
    ws.send(Message::text(welcome)).await.unwrap();

    async fn next_answer(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        want: &str,
        last_state: &mut Option<steery_sdk::wire::harness::LiveState>,
    ) -> (Option<serde_json::Value>, Option<String>, Option<String>) {
        use futures_util::StreamExt;
        use steery_sdk::wire::door::PluginFrame;
        use tokio_tungstenite::tungstenite::Message;
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let msg = tokio::time::timeout_at(deadline, ws.next())
                .await
                .expect("timed out waiting for answer")
                .unwrap()
                .unwrap();
            let Message::Text(text) = msg else { continue };
            match serde_json::from_str::<PluginFrame>(&text) {
                Ok(PluginFrame::State { state }) => *last_state = Some(state),
                Ok(PluginFrame::Answer {
                    id,
                    ok,
                    refused,
                    error,
                }) if id == want => return (ok, refused, error),
                _ => {}
            }
        }
    }

    async fn wait_settled(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
        last_state: &mut Option<steery_sdk::wire::harness::LiveState>,
        count: usize,
    ) -> Vec<steery_sdk::wire::harness::LiveSettled> {
        use futures_util::StreamExt;
        use steery_sdk::wire::door::PluginFrame;
        use tokio_tungstenite::tungstenite::Message;
        if let Some(state) = last_state.as_ref()
            && state.idle == Some(true)
            && state.settled.len() == count
        {
            return state.settled.clone();
        }
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let msg = tokio::time::timeout_at(deadline, ws.next())
                .await
                .expect("timed out waiting for settled state")
                .unwrap()
                .unwrap();
            let Message::Text(text) = msg else { continue };
            if let Ok(PluginFrame::State { state }) = serde_json::from_str::<PluginFrame>(&text) {
                let done = state.idle == Some(true) && state.settled.len() == count;
                let settled = state.settled.clone();
                *last_state = Some(state);
                if done {
                    return settled;
                }
            }
        }
    }

    let mut last_state = Some(state);

    // 2. Ask::Pick switches both model and thinking level cleanly.
    let pick_both = serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
        id: "p1".into(),
        model: Some("gemini-4-carbon".into()),
        thinking: Some("low".into()),
    }))
    .unwrap();
    ws.send(Message::text(pick_both)).await.unwrap();
    let (ok, refused, _) = next_answer(&mut ws, "p1", &mut last_state).await;
    assert_eq!(refused, None);
    let picked = ok.unwrap();
    assert_eq!(picked["model"], "gemini-4-carbon");
    assert_eq!(picked["thinking"], "low");

    // 3. Joined model name normalizes to base model + thinking level.
    let pick_joined = serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
        id: "p2".into(),
        model: Some("gemini-4-neon-xhigh".into()),
        thinking: None,
    }))
    .unwrap();
    ws.send(Message::text(pick_joined)).await.unwrap();
    let (ok, refused, _) = next_answer(&mut ws, "p2", &mut last_state).await;
    assert_eq!(refused, None);
    let picked = ok.unwrap();
    assert_eq!(picked["model"], "gemini-4-neon");
    assert_eq!(picked["thinking"], "xhigh");

    // 4. Orchestrator model has no thought_level option: picking thinking refuses cleanly.
    let pick_bad = serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
        id: "p3".into(),
        model: Some("gemini-pro-orchestrator-neon".into()),
        thinking: Some("high".into()),
    }))
    .unwrap();
    ws.send(Message::text(pick_bad)).await.unwrap();
    let (_, refused, _) = next_answer(&mut ws, "p3", &mut last_state).await;
    assert_eq!(
        refused.as_deref(),
        Some(steery_sdk::refusal::SELECTION_UNSUPPORTED)
    );

    // 5. Immediate mid-turn force-steer: s1 stays open until s2 arrives; s2 immediately sends
    // `session/cancel` so s1 aborts and s2 enters as the next prompt with `taken_at` at once.
    let s1 = serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
        id: "s1".into(),
        words: "first prompt".into(),
        mode: DoorSayMode::Steer,
        idle: false,
        throw: None,
    }))
    .unwrap();
    ws.send(Message::text(s1)).await.unwrap();
    let (ok, refused, _) = next_answer(&mut ws, "s1", &mut last_state).await;
    assert_eq!(refused, None);
    assert!(ok.unwrap().get("taken_at").is_some());

    let s2 = serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
        id: "s2".into(),
        words: "mid-turn steer".into(),
        mode: DoorSayMode::Steer,
        idle: false,
        throw: None,
    }))
    .unwrap();
    ws.send(Message::text(s2)).await.unwrap();
    let (ok, refused, _) = next_answer(&mut ws, "s2", &mut last_state).await;
    assert_eq!(refused, None);
    assert!(
        ok.unwrap().get("taken_at").is_some(),
        "mid-turn force-steer cancels running turn and enters immediately with taken_at"
    );

    let settled = wait_settled(&mut ws, &mut last_state, 2).await;
    assert_eq!(settled.len(), 2);
    assert_eq!(settled[0].says, vec!["s1"]);
    assert!(!settled[0].failed);
    assert_eq!(settled[1].says, vec!["s2"]);
    assert!(!settled[1].failed);
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains(r#"{"cancel": true}"#),
        "mid-turn steer must send session/cancel immediately: {logged}"
    );

    // 6. Silent `⚠` end_turn refusal settles with failed=true and the refusal message.
    let q = serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
        id: "s3".into(),
        words: "quota".into(),
        mode: DoorSayMode::Steer,
        idle: true,
        throw: None,
    }))
    .unwrap();
    ws.send(Message::text(q)).await.unwrap();
    let (_, refused, _) = next_answer(&mut ws, "s3", &mut last_state).await;
    assert_eq!(refused, None);

    let settled = wait_settled(&mut ws, &mut last_state, 3).await;
    assert!(settled[2].failed);
    assert_eq!(
        settled[2].error.as_deref(),
        Some("Individual quota reached. Resets in 3h10m24s.")
    );

    // 7. SIGTERM closes cleanly and releases lock.
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = child.wait().unwrap();
    assert!(status.success(), "kept turn exited cleanly: {status}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn antigravity_bare_toolless_kept_door_streams_live_and_rejects_permissions() {
    use futures_util::{SinkExt, StreamExt};
    use steery_sdk::wire::door::{Ask, DoorSayMode, LiveStop, PluginFrame, RuntimeFrame};
    use steery_sdk::wire::harness::Voice;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use std::os::unix::fs::PermissionsExt;

    let root = std::env::temp_dir().join(format!(
        "steery-agy-bare-live-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    let bare_file = root.join("bare-system.txt");
    std::fs::write(&bare_file, "SYSTEM: draw strokes only").unwrap();
    let seen_prompts = root.join("prompts.log");
    let seen_perms = root.join("perms.log");

    let agent = root.join("fake-agy-bare");
    std::fs::write(
        &agent,
        format!(
            r#"#!/usr/bin/env python3
import json, sys

prompts_log = {prompts_log:?}
perms_log = {perms_log:?}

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
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": "sess-bare-live"}}}})
    elif method == "session/prompt":
        text = "".join(p.get("text", "") for p in msg["params"].get("prompt", []))
        with open(prompts_log, "a") as f:
            f.write(json.dumps(text) + "\n")
        # Attempt a tool permission call; BareTools::None must reject it immediately.
        send({{
            "jsonrpc": "2.0",
            "id": 9001,
            "method": "session/request_permission",
            "params": {{
                "sessionId": "sess-bare-live",
                "toolCall": {{"toolCallId": "tc-1", "title": "run_command"}},
                "options": [
                    {{"optionId": "allow_once", "kind": "allow_once", "name": "Allow"}},
                    {{"optionId": "reject_once", "kind": "reject_once", "name": "Reject"}},
                ],
            }},
        }})
        perm_line = sys.stdin.readline()
        with open(perms_log, "a") as f:
            f.write(perm_line)
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": "sess-bare-live",
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": "{{\"op\":\"shape\"}}\n"}},
                }},
            }},
        }})
        send({{"jsonrpc": "2.0", "id": mid, "result": {{"stopReason": "end_turn"}}}})
"#,
            prompts_log = seen_prompts,
            perms_log = seen_perms,
        ),
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let door_url = format!("ws://{addr}/door");

    let mut child = Command::new(env!("CARGO_BIN_EXE_steery-driver-antigravity"))
        .args([
            "turn",
            "--binary",
            agent.to_str().unwrap(),
            "new",
            "--bare",
            bare_file.to_str().unwrap(),
            "--bare-tools",
            "none",
            "--door",
            &door_url,
        ])
        .current_dir(&work)
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let (stream, _) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

    let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
    let hello: PluginFrame = serde_json::from_str(first.as_str()).unwrap();
    assert!(matches!(
        hello,
        PluginFrame::Hello {
            ref harness,
            ref session_id,
            ..
        } if harness == "antigravity" && session_id == "sess-bare-live"
    ));

    let welcome = serde_json::to_string(&RuntimeFrame::Welcome {
        door: steery_sdk::wire::door::DOOR,
        entries: None,
        live: true,
        program_status: false,
        dialog: false,
        call_details: true,
    })
    .unwrap();
    ws.send(Message::text(welcome)).await.unwrap();

    let say = serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
        id: "s1".into(),
        words: "draw a circle".into(),
        mode: DoorSayMode::Steer,
        idle: false,
        throw: None,
    }))
    .unwrap();
    ws.send(Message::text(say)).await.unwrap();

    let mut live_text = String::new();
    let mut live_stop = None;
    let mut settled = false;
    while let Some(Ok(Message::Text(text))) =
        tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap()
    {
        let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
        match frame {
            PluginFrame::Live(live) => {
                for part in live.parts {
                    if part.voice == Voice::Agent {
                        live_text.push_str(&part.text);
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
    assert_eq!(live_text, "{\"op\":\"shape\"}\n");
    assert_eq!(live_stop, Some(LiveStop::Stop));

    let prompt_log = std::fs::read_to_string(&seen_prompts).unwrap();
    let first_prompt: String =
        serde_json::from_str(prompt_log.lines().next().expect("logged prompt")).unwrap();
    assert_eq!(
        first_prompt,
        "<steery kind=\"context\">\nSYSTEM: draw strokes only\n</steery>\n\ndraw a circle"
    );
    let perm_log = std::fs::read_to_string(&seen_perms).unwrap();
    assert!(
        perm_log.contains("reject_once"),
        "BareTools::None must reject tool permissions immediately: {perm_log}"
    );

    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = child.wait().unwrap();
    assert!(status.success(), "kept bare turn exited cleanly: {status}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn kept_coding_turn_streams_thoughts_and_rich_tool_calls() {
    use futures_util::{SinkExt, StreamExt};
    use std::os::unix::fs::PermissionsExt;
    use steery_sdk::wire::door::{Ask, DoorSayMode, LiveStop, PluginFrame, RuntimeFrame};
    use steery_sdk::wire::harness::{Group, Voice};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let root = std::env::temp_dir().join(format!("acp-coding-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let agent = root.join("fake-agy-coding");
    std::fs::write(
        &agent,
        r#"#!/usr/bin/env python3
import json, sys, time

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
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": "sess-code-live"}})
    elif method == "session/prompt":
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "sess-code-live",
            "update": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Checking ACP door."}}
        }})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "sess-code-live",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc_1",
                "title": "Run tests",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"command": "cargo test -p acp-family"}
            }
        }})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "sess-code-live",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc_1",
                "status": "in_progress",
                "content": [{"type": "content", "content": {"type": "text", "text": "test door::wake ... ok\n"}}]
            }
        }})
        time.sleep(0.08)
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "sess-code-live",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc_1",
                "status": "completed"
            }
        }})
        send({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "sess-code-live",
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Verified."}}
        }})
        send({"jsonrpc": "2.0", "id": mid, "result": {"stopReason": "end_turn"}})
"#,
    )
    .unwrap();
    std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let door_url = format!("ws://{addr}/door");

    let mut child = Command::new(env!("CARGO_BIN_EXE_steery-driver-antigravity"))
        .args([
            "turn",
            "--binary",
            agent.to_str().unwrap(),
            "new",
            "--door",
            &door_url,
        ])
        .current_dir(&work)
        .env("HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let (stream, _) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
    let _ = ws.next().await.unwrap().unwrap();
    let welcome = serde_json::to_string(&RuntimeFrame::Welcome {
        door: steery_sdk::wire::door::DOOR,
        entries: None,
        live: true,
        program_status: false,
        dialog: false,
        call_details: true,
    })
    .unwrap();
    ws.send(Message::text(welcome)).await.unwrap();

    let say = serde_json::to_string(&RuntimeFrame::Ask(Ask::Say {
        id: "s1".into(),
        words: "run tests".into(),
        mode: DoorSayMode::Steer,
        idle: false,
        throw: None,
    }))
    .unwrap();
    ws.send(Message::text(say)).await.unwrap();

    let mut thought = String::new();
    let mut agent_text = String::new();
    let mut saw_tool_stop = false;
    let mut saw_rich_call = None;
    let mut saw_ended = false;
    while let Some(Ok(Message::Text(text))) =
        tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
            .await
            .unwrap()
    {
        match serde_json::from_str::<PluginFrame>(text.as_str()).unwrap() {
            PluginFrame::Live(live) => {
                for p in live.parts {
                    match p.voice {
                        Voice::Thought => thought.push_str(&p.text),
                        Voice::Agent => agent_text.push_str(&p.text),
                        _ => {}
                    }
                }
                if live.end.as_ref().is_some_and(|e| e.stop == LiveStop::ToolUse) {
                    saw_tool_stop = true;
                }
            }
            PluginFrame::State { state } => {
                if let Some(c) = state
                    .calls
                    .iter()
                    .find(|c| c.id == "tc_1" && c.output.is_some())
                {
                    saw_rich_call = Some(c.clone());
                }
                if state.ended.iter().any(|e| e.id == "tc_1") {
                    saw_ended = true;
                }
                if !state.settled.is_empty() {
                    break;
                }
            }
            _ => {}
        }
    }
    assert_eq!(thought, "Checking ACP door.");
    assert_eq!(agent_text, "Verified.");
    assert!(saw_tool_stop, "expected LiveStop::ToolUse rotation on tool_call");
    let call = saw_rich_call.expect("expected rich ACP LiveCall with output");
    assert_eq!(call.group, Some(Group::Shell));
    assert_eq!(call.detail.as_deref(), Some("cargo test -p acp-family"));
    assert!(
        call.output
            .as_deref()
            .is_some_and(|o| o.contains("test door::wake ... ok")),
        "unexpected ACP call output: {:?}",
        call.output
    );
    assert!(saw_ended, "expected tc_1 in LiveState.ended");

    let pid = child.id().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid]).status();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&root);
}

/// When Antigravity's `session/new` opens without a model catalog (as `agy 1.6.3` does during
/// transient backend model-fetch failures, returning only `mode` in `configOptions`), the turn
/// must fail with `unavailable` instead of sending `session/set_config_option` and reporting a
/// false `model-missing` (`Unknown model ID: gemini-4-neon`). A genuinely missing model against a
/// populated catalog still classifies as `model-missing`.
#[tokio::test]
async fn antigravity_missing_model_catalog_reports_unavailable_not_model_missing() {
    use futures_util::{SinkExt, StreamExt};
    use steery_sdk::wire::door::{Ask, PluginFrame, RuntimeFrame};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let root = std::env::temp_dir().join(format!(
        "steery-antigravity-missing-catalog-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let binary = root.join("harness");
    let log = root.join("log");
    let script = r#"#!/usr/bin/env python3
import json, os, sys

log = open(os.environ["FAKE_LOG"], "a")
mode = os.environ["CATALOG_MODE"]

def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    method, id = msg.get("method"), msg.get("id")
    log.write(json.dumps({"method": method, "params": msg.get("params")}) + "\n")
    log.flush()
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        if mode == "empty":
            opts = [{
                "id": "mode",
                "name": "Mode",
                "category": "mode",
                "type": "select",
                "currentValue": "default",
                "options": [{"value": "default", "name": "Default"}],
            }]
        else:
            opts = [{
                "id": "model",
                "name": "Model",
                "category": "model",
                "type": "select",
                "currentValue": "gemini-4-carbon",
                "options": [{"value": "gemini-4-carbon", "name": "Gemini Carbon"}],
            }]
        send({"jsonrpc": "2.0", "id": id, "result": {"sessionId": "sess-cat-1", "configOptions": opts}})
    elif method == "session/set_config_option":
        val = msg["params"]["value"]
        send({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": f"Unknown model ID: {val}"}})
"#;
    std::fs::write(&binary, script).unwrap();
    std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    // Helper: ask the real antigravity driver RPC server to classify a stderr line via `turn/read`.
    let classify_stderr = async |home: &Path, stderr_line: &str| -> steery_sdk::wire::harness::TurnLine {
        use steery_sdk::{client::Client, method, wire};
        let driver = Client::spawn(Path::new(bin("antigravity")), &[], None)
            .await
            .unwrap();
        let init = wire::InitializeParams {
            protocol: steery_sdk::PROTOCOLS.to_vec(),
            runtime: wire::Runtime {
                release: "7.1.798".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.to_path_buf(),
            config: home.join(".config/steery"),
            settings: Default::default(),
            methods: None,
        };
        assert_eq!(
            driver.initialize(&init).await.unwrap().protocol,
            steery_sdk::LIVE_CALL_DETAILS
        );
        let raw = driver
            .call(
                method::TURN_READ,
                serde_json::to_value(&wire::harness::TurnRead {
                    turn: "t1".into(),
                    stream: wire::harness::Stream::Stderr,
                    line: stderr_line.to_owned(),
                    delivery: None,
                })
                .unwrap(),
                WAIT,
            )
            .await
            .unwrap();
        serde_json::from_value(raw).unwrap()
    };

    // 1. Empty model catalog on `new --model gemini-4-neon`: fails with `unavailable` without
    // calling `session/set_config_option`, and `turn/read` classifies it as `unavailable`.
    let out = Command::new(bin("antigravity"))
        .args(["turn", "--binary"])
        .arg(&binary)
        .args(["new", "--model", "gemini-4-neon", "--thinking", "high"])
        .current_dir(&root)
        .env("HOME", &root)
        .env("FAKE_LOG", &log)
        .env("CATALOG_MODE", "empty")
        .env_remove("STEERY_STARTED")
        .env_remove("STEERY_ISOLATED_MCP_CONFIG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr_empty = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    assert!(
        stderr_empty.starts_with("unavailable:"),
        "expected unavailable refusal, got: {stderr_empty}"
    );
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        !logged.contains("session/set_config_option"),
        "must not call session/set_config_option when model catalog failed to load: {logged}"
    );
    let classified_empty = classify_stderr(&root, &stderr_empty).await;
    assert_eq!(
        classified_empty
            .outcome
            .as_ref()
            .map(|o| o.word.as_str()),
        Some(steery_sdk::refusal::UNAVAILABLE),
        "turn/read must classify empty-catalog failure as unavailable, not model-missing: {classified_empty:?}"
    );

    // 2. Kept door opened without `--model` on an empty model catalog refuses `Ask::Pick` with
    // `unavailable` instead of sending `session/set_config_option`.
    let _ = std::fs::write(&log, "");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("ws://{addr}/door");
    let mut door_child = Command::new(bin("antigravity"))
        .args(["turn", "--binary"])
        .arg(&binary)
        .args(["new", "--door", &url])
        .current_dir(&root)
        .env("HOME", &root)
        .env("FAKE_LOG", &log)
        .env("CATALOG_MODE", "empty")
        .env_remove("STEERY_STARTED")
        .env_remove("STEERY_ISOLATED_MCP_CONFIG")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (stream, _) = tokio::time::timeout(WAIT, listener.accept())
        .await
        .expect("door dial")
        .unwrap();
    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
    let _ = ws.next().await.unwrap().unwrap();
    let welcome = serde_json::to_string(&RuntimeFrame::Welcome {
        door: steery_sdk::wire::door::DOOR,
        entries: None,
        live: false,
        program_status: false,
        dialog: false,
        call_details: false,
    })
    .unwrap();
    ws.send(Message::text(welcome)).await.unwrap();
    let pick = serde_json::to_string(&RuntimeFrame::Ask(Ask::Pick {
        id: "pick-empty".into(),
        model: Some("gemini-4-neon".into()),
        thinking: Some("high".into()),
    }))
    .unwrap();
    ws.send(Message::text(pick)).await.unwrap();
    let mut refused_word = None;
    let deadline = tokio::time::Instant::now() + WAIT;
    while let Ok(Some(Ok(Message::Text(text)))) =
        tokio::time::timeout_at(deadline, ws.next()).await
    {
        if let Ok(PluginFrame::Answer { id, refused, .. }) =
            serde_json::from_str::<PluginFrame>(&text)
            && id == "pick-empty"
        {
            refused_word = refused;
            break;
        }
    }
    assert_eq!(
        refused_word.as_deref(),
        Some(steery_sdk::refusal::UNAVAILABLE),
        "door Ask::Pick on empty model catalog must return unavailable"
    );
    let pid = door_child.id().to_string();
    let _ = Command::new("kill").args(["-TERM", &pid]).status();
    let _ = door_child.wait();

    // 3. Control case: populated model catalog (`gemini-4-carbon` only) rejecting `gemini-4-neon`
    // still classifies as `model-missing`.
    let out_populated = Command::new(bin("antigravity"))
        .args(["turn", "--binary"])
        .arg(&binary)
        .args(["new", "--model", "gemini-4-neon"])
        .current_dir(&root)
        .env("HOME", &root)
        .env("FAKE_LOG", &log)
        .env("CATALOG_MODE", "populated")
        .env_remove("STEERY_STARTED")
        .env_remove("STEERY_ISOLATED_MCP_CONFIG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(!out_populated.status.success());
    let stderr_pop = String::from_utf8_lossy(&out_populated.stderr)
        .trim()
        .to_owned();
    assert!(
        stderr_pop.contains("Unknown model ID: gemini-4-neon"),
        "expected Unknown model ID on populated catalog, got: {stderr_pop}"
    );
    let classified_pop = classify_stderr(&root, &stderr_pop).await;
    assert_eq!(
        classified_pop.outcome.as_ref().map(|o| o.word.as_str()),
        Some(steery_sdk::refusal::MODEL_MISSING),
        "genuinely missing model against populated catalog must stay model-missing: {classified_pop:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
