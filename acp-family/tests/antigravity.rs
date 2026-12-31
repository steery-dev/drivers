//! End-to-end protocol tests of the real `steery-driver-antigravity` binary.
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use steery_sdk::client::Client;
use steery_sdk::{method, wire};

/// A short-lived hook process (`steery hook antigravity`) starts a fresh driver with an empty
/// in-memory model cache. `hook/read` must resolve `modelName` from the disk model cache
/// (`<config>/antigravity/models.json`) when present and return no model when absent, without
/// ever spawning `agy models` or `agy acp`. The long-lived driver at protocol 24 lists what
/// `agy acp` offers, each model with whose road it is: Google's Gemini the maker's own,
/// Claude another company's.
#[tokio::test]
async fn hook_read_uses_disk_model_cache_without_spawning_agy() {
    let dir = std::env::temp_dir().join(format!(
        "steery-antigravity-hook-cache-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    let cfg = dir.join("config");
    let bin = dir.join("bin");
    let sentinel = dir.join("agy-ran");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    // Trap `agy` on PATH: if the driver ever spawns `agy`, this touches `sentinel`.
    let fake_agy = bin.join("agy");
    std::fs::write(
        &fake_agy,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", sentinel.display()),
    )
    .unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let spawn = |protocol: Vec<u32>| {
        let home = home.clone();
        let cfg = cfg.clone();
        let args = vec![
            "-i".to_owned(),
            format!("HOME={}", home.display()),
            format!("PATH={}:/usr/bin:/bin", bin.display()),
            env!("CARGO_BIN_EXE_steery-driver-antigravity").to_owned(),
        ];
        async move {
            let driver = Client::spawn(Path::new("/usr/bin/env"), &args, None)
                .await
                .unwrap();
            let init = wire::InitializeParams {
                protocol,
                runtime: wire::Runtime {
                    release: "7.1.502".into(),
                    os: std::env::consts::OS.into(),
                    arch: std::env::consts::ARCH.into(),
                },
                home,
                config: cfg,
                settings: Default::default(),
                methods: None,
            };
            driver.initialize(&init).await.unwrap();
            driver
        }
    };

    let hook_params = || {
        json!({
            "event": "SessionStart",
            "document": json!({
                "conversationId": "conv-1",
                "modelName": "gemini-4-neon-high",
                "cwd": "/tmp"
            }).to_string()
        })
    };

    // 1. Cold config (no models.json): moment returned with model=None, `agy` never spawned.
    let cold = spawn(steery_sdk::PROTOCOLS.to_vec()).await;
    assert_eq!(cold.protocol(), Some(steery_sdk::LIVE_CALL_DETAILS));
    let cold_out: wire::harness::HookMoment = serde_json::from_value(
        cold.call(method::HOOK_READ, hook_params(), Duration::from_secs(5))
            .await
            .unwrap(),
    )
    .unwrap();
    cold.shutdown().await.unwrap();
    let cold_moment = cold_out.moment.expect("SessionStart yields a moment");
    assert_eq!(cold_moment.external_id, "conv-1");
    assert_eq!(cold_moment.model, None);
    assert_eq!(cold_moment.thinking, None);
    assert!(
        !sentinel.exists(),
        "hook/read must never spawn agy on a cold driver"
    );

    // 2. Warm config (`antigravity/models.json` persisted by long-lived daemon): resolves model
    // and thinking level in a fresh process without spawning `agy`.
    std::fs::create_dir_all(cfg.join("antigravity")).unwrap();
    std::fs::write(
        cfg.join("antigravity/models.json"),
        serde_json::to_vec(&[wire::harness::Model {
            provider: None,
            model: "gemini-4-neon".into(),
            label: Some("Gemini 4 Neon".into()),
            thinking: vec!["low".into(), "high".into()],
            cost: None,
            runs: Vec::new(),
            access: None,
        }])
        .unwrap(),
    )
    .unwrap();

    let warm = spawn(steery_sdk::PROTOCOLS.to_vec()).await;
    assert_eq!(warm.protocol(), Some(steery_sdk::LIVE_CALL_DETAILS));
    let warm_out: wire::harness::HookMoment = serde_json::from_value(
        warm.call(method::HOOK_READ, hook_params(), Duration::from_secs(5))
            .await
            .unwrap(),
    )
    .unwrap();
    // 3. `start` on a fresh driver with disk-cached models must return a launch plan without
    // spawning `agy` when the requested model and thinking level are in `models.json`.
    let start_out: wire::harness::Launch = serde_json::from_value(
        warm.call(
            method::START,
            json!({
                "act": "new",
                "cwd": home,
                "folder": dir.join("turn"),
                "worktree": false,
                "model": "gemini-4-neon",
                "thinking": "high"
            }),
            Duration::from_secs(5),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(start_out.argv.iter().any(|arg| arg == "gemini-4-neon"));
    assert!(start_out.argv.iter().any(|arg| arg == "high"));
    let warm_moment = warm_out.moment.expect("SessionStart yields a moment");
    assert_eq!(warm_moment.external_id, "conv-1");
    assert_eq!(warm_moment.model.as_deref(), Some("gemini-4-neon"));
    assert_eq!(warm_moment.thinking.as_deref(), Some("high"));
    assert!(
        !sentinel.exists(),
        "hook/read and start must use disk-cached models without spawning agy"
    );
    // 4. An unlisted model on an unrefreshed driver defers model validation post-mount
    // (never spawning host `agy models`/`agy acp` before a bundle overlay mounts).
    let deferred: wire::harness::Launch = serde_json::from_value(
        warm.call(
            method::START,
            json!({
                "act": "new",
                "cwd": home,
                "folder": dir.join("turn"),
                "worktree": false,
                "model": "gemini-9-future",
                "thinking": "high"
            }),
            Duration::from_secs(5),
        )
        .await
        .unwrap(),
    )
    .unwrap();
    assert!(deferred.argv.iter().any(|arg| arg == "gemini-9-future"));
    assert!(
        !sentinel.exists(),
        "start must defer unlisted-model validation post-mount without spawning host agy"
    );
    warm.shutdown().await.unwrap();

    // 3. The long-lived driver lists the models `agy acp` offers in a session of its own.
    let session = json!({"jsonrpc": "2.0", "id": 2, "result": {"sessionId": "s1", "configOptions": [
        {"id": "model", "currentValue": "gemini-4-neon", "options": [
            {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
            {"value": "claude-opus-5-5", "name": "Claude Opus 5.5"}]},
        {"id": "thought_level", "options": [{"value": "low"}, {"value": "high"}]}]}});
    std::fs::write(
        &fake_agy,
        format!(
            "#!/bin/sh\n\
             [ \"$1\" = acp ] || exit 0\n\
             read l; echo '{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{}}}}'\n\
             read l; echo '{session}'\n\
             read l; echo '{{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"configOptions\":[]}}}}'\n\
             read l; echo '{{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{{}}}}'\n\
             read l\n"
        ),
    )
    .unwrap();
    let lister = spawn(vec![steery_sdk::PROTOCOLS[0]]).await;
    let listed = lister
        .call(method::MODELS, json!({}), Duration::from_secs(30))
        .await
        .unwrap();
    lister.shutdown().await.unwrap();
    let roads: Vec<(&str, &str)> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| {
            (
                model["model"].as_str().unwrap(),
                model["access"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        roads,
        [("gemini-4-neon", "maker"), ("claude-opus-5-5", "third_party")]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Kept Antigravity ACP turns must keep reporting running (`idle: Some(false)`, active `turn` or
/// `jobs > 0`) when a prompt ends with non-daemon background tasks running (`Stop` with
/// `fullyIdle: false`) and when the session later wakes autonomously on `<SYSTEM_MESSAGE>`
/// (`PreInvocation` hook and/or ACP `session/update` notifications without an active
/// `session/prompt`), while ignoring sub-agent `Stop` hooks and returning to idle immediately on
/// the lead's `Stop(fullyIdle: true)`.
#[tokio::test]
async fn kept_turn_reports_running_across_background_task_and_autonomous_wakeup() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use steery_sdk::wire::door::{Ask, DoorSayMode, DoorStopped, PluginFrame, RuntimeFrame};
    use steery_sdk::wire::harness::LiveState;
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let dir = std::env::temp_dir().join(format!(
        "steery-antigravity-bg-wake-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    let turn_dir = dir.join("turn");
    let gemini_dir = turn_dir.join("gemini");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    // Control FIFO lets the test drive the mock `agy acp` server step-by-step after `session/prompt`
    // has already returned `end_turn`, exercising real `hooks.json` `steery_door` commands.
    let ctl = dir.join("ctl");
    let cancelled = dir.join("cancelled");
    let fake_agy = bin.join("agy");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys, threading, time

gemini_dir = None
args = sys.argv[1:]
for i, a in enumerate(args):
    if a == "--gemini-dir" and i + 1 < len(args):
        gemini_dir = args[i + 1]

hooks_path = os.path.join(gemini_dir, "config", "hooks.json") if gemini_dir else None

def fire_hook(event, payload):
    if not hooks_path or not os.path.exists(hooks_path):
        return
    cfg = json.load(open(hooks_path))
    for group in cfg.values():
        for h in group.get(event, []):
            cmd = h.get("command")
            if cmd:
                subprocess.run(cmd, shell=True, input=json.dumps(payload), text=True, check=False)

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

ctl_path = {ctl:?}
cancel_path = {cancelled:?}

def watch_ctl():
    seen = 0
    while True:
        if os.path.exists(ctl_path):
            with open(ctl_path) as f:
                lines = f.read().splitlines()
            for line in lines[seen:]:
                seen += 1
                cmd = json.loads(line)
                op = cmd["op"]
                if op == "hook":
                    fire_hook(cmd["event"], cmd["payload"])
                elif op == "emit":
                    emit(cmd["msg"])
        time.sleep(0.02)

threading.Thread(target=watch_ctl, daemon=True).start()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        emit({{"jsonrpc": "2.0", "id": req_id, "result": {{}}}})
    elif method == "session/new":
        emit({{"jsonrpc": "2.0", "id": req_id, "result": {{
            "sessionId": "s-bg-wake",
            "configOptions": [{{"id": "model", "currentValue": "gemini-4-neon", "options": [{{"value": "gemini-4-neon"}}]}}]
        }}}})
    elif method == "session/prompt":
        fire_hook("PreInvocation", {{"conversationId": "s-bg-wake", "invocationNum": 0}})
        emit({{"jsonrpc": "2.0", "method": "session/update", "params": {{
            "sessionId": "s-bg-wake",
            "update": {{"sessionUpdate": "tool_call", "toolCallId": "bg-1", "status": "in_progress", "name": "run_command"}}
        }}}})
        # Background task still running when prompt ends early (mirrors Dec 17 step 309 / non-daemon bg task).
        fire_hook("Stop", {{"conversationId": "s-bg-wake", "fullyIdle": False, "terminationReason": "ERROR"}})
        emit({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})
    elif method == "session/cancel":
        open(cancel_path, "w").write("cancelled")
"#,
        ctl = ctl.to_string_lossy(),
        cancelled = cancelled.to_string_lossy(),
    );
    std::fs::write(&fake_agy, script).unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Start a real loopback plugin-door WebSocket server.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let door_url = format!("ws://{addr}/door");

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_steery-driver-antigravity"))
        .args([
            "turn",
            "--binary",
            fake_agy.to_str().unwrap(),
            "new",
            "--door",
            &door_url,
            "--gemini-dir",
            gemini_dir.to_str().unwrap(),
            "--folder",
            turn_dir.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    // Drain child stdout so the pipe never stalls.
    let stdout = child.stdout.take().unwrap();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(_)) = lines.next_line().await {}
    });

    let (tcp, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("turn connects to door")
        .unwrap();
    let ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let (mut sink, mut source) = ws.split();

    // Read Hello and reply Welcome.
    let hello = tokio::time::timeout(Duration::from_secs(5), source.next())
        .await
        .expect("hello frame")
        .unwrap()
        .unwrap();
    let PluginFrame::Hello { session_id, .. } =
        serde_json::from_str::<PluginFrame>(hello.to_text().unwrap()).unwrap()
    else {
        panic!("expected Hello frame");
    };
    assert_eq!(session_id, "s-bg-wake");

    let welcome = RuntimeFrame::Welcome {
        door: steery_sdk::wire::door::DOOR,
        entries: None,
        live: false,
        dialog: false,
        program_status: false,
        call_details: true,
    };
    sink.send(Message::text(serde_json::to_string(&welcome).unwrap()))
        .await
        .unwrap();

    // Helpers: read frames until predicate matches a LiveState, recording any Answer frames too.
    type DoorSource = futures_util::stream::SplitStream<
        tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    >;
    async fn wait_state(
        source: &mut DoorSource,
        answers: &mut Vec<PluginFrame>,
        pred: impl Fn(&LiveState) -> bool,
    ) -> LiveState {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let next = tokio::time::timeout(remaining, source.next())
                .await
                .expect("timed out waiting for expected LiveState")
                .expect("door stream closed")
                .expect("ws read error");
            if let Message::Text(text) = next {
                match serde_json::from_str::<PluginFrame>(text.as_str()).unwrap() {
                    PluginFrame::State { state } if pred(&state) => return state,
                    other @ PluginFrame::Answer { .. } => answers.push(other),
                    _ => {}
                }
            }
        }
    }

    async fn wait_answer(
        source: &mut DoorSource,
        answers: &mut Vec<PluginFrame>,
        want_id: &str,
    ) -> PluginFrame {
        if let Some(pos) = answers.iter().position(
            |f| matches!(f, PluginFrame::Answer { id, .. } if id == want_id),
        ) {
            return answers.remove(pos);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let next = tokio::time::timeout(remaining, source.next())
                .await
                .expect("timed out waiting for Answer")
                .expect("door stream closed")
                .expect("ws read error");
            if let Message::Text(text) = next
                && let Ok(frame @ PluginFrame::Answer { .. }) =
                    serde_json::from_str::<PluginFrame>(text.as_str())
            {
                if matches!(&frame, PluginFrame::Answer { id, .. } if id == want_id) {
                    return frame;
                }
                answers.push(frame);
            }
        }
    }

    let mut answers: Vec<PluginFrame> = Vec::new();

    let push_ctl = |cmd: serde_json::Value| {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ctl)
            .unwrap();
        writeln!(f, "{cmd}").unwrap();
    };

    // 1. Send initial prompt. Mock `agy` fires Stop(fullyIdle: false) and answers `end_turn`.
    let say1 = RuntimeFrame::Ask(Ask::Say {
        id: "say-1".into(),
        words: "start background build".into(),
        mode: DoorSayMode::Steer,
        idle: false,
        throw: None,
    });
    sink.send(Message::text(serde_json::to_string(&say1).unwrap()))
        .await
        .unwrap();

    // After prompt 1 settles, `turn` is None, `settled` has say-1, and `jobs == 1` + `idle == Some(false)`
    // keeps the runtime emitting `execution=running` while the background shell task runs.
    let bg_state = wait_state(&mut source, &mut answers, |s| {
        !s.settled.is_empty() && s.turn.is_none() && s.jobs == 1 && s.idle == Some(false)
    })
    .await;
    assert_eq!(bg_state.idle, Some(false));
    assert_eq!(bg_state.jobs, 1);

    // An idle-only chase while background tasks are pending must be refused `harness-busy`.
    let chase = RuntimeFrame::Ask(Ask::Say {
        id: "chase-1".into(),
        words: "quiet chase".into(),
        mode: DoorSayMode::Steer,
        idle: true,
        throw: None,
    });
    sink.send(Message::text(serde_json::to_string(&chase).unwrap()))
        .await
        .unwrap();
    let chase_ans = wait_answer(&mut source, &mut answers, "chase-1").await;
    assert!(
        matches!(&chase_ans, PluginFrame::Answer { refused: Some(word), .. } if word == "harness-busy"),
        "idle chase must be refused harness-busy during background wait, got {chase_ans:?}"
    );

    // 2. Background task wakes Antigravity via <SYSTEM_MESSAGE>: PreInvocation fires with NO
    // `session/prompt` in flight. `LiveState` immediately reports active `turn` + `idle: Some(false)`.
    push_ctl(json!({
        "op": "hook",
        "event": "PreInvocation",
        "payload": {"conversationId": "s-bg-wake", "invocationNum": 0}
    }));
    let wake_state = wait_state(&mut source, &mut answers, |s| {
        s.turn.is_some() && s.idle == Some(false) && s.jobs == 0
    })
    .await;
    assert!(wake_state.turn.as_ref().unwrap().says.is_empty());

    // A sub-agent's Stop(fullyIdle: true) must NEVER clear the lead's running wakeup.
    push_ctl(json!({
        "op": "hook",
        "event": "Stop",
        "payload": {"conversationId": "sub-agent-99", "fullyIdle": true}
    }));
    // Emit a tool call and completion during the autonomous wakeup; after completion, `turn` stays Some.
    push_ctl(json!({
        "op": "emit",
        "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s-bg-wake",
            "update": {"sessionUpdate": "tool_call", "toolCallId": "wake-call-1", "status": "in_progress", "name": "read_file"}
        }}
    }));
    let calling_state = wait_state(&mut source, &mut answers, |s| {
        s.turn.is_some() && s.calls.iter().any(|c| c.id == "wake-call-1")
    })
    .await;
    assert_eq!(calling_state.idle, Some(false));

    push_ctl(json!({
        "op": "emit",
        "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s-bg-wake",
            "update": {"sessionUpdate": "tool_call_update", "toolCallId": "wake-call-1", "status": "completed", "name": "read_file"}
        }}
    }));
    let thinking_state = wait_state(&mut source, &mut answers, |s| {
        s.turn.is_some() && s.calls.is_empty() && s.idle == Some(false)
    })
    .await;
    assert_eq!(thinking_state.idle, Some(false));

    // 3. Lead's Stop(fullyIdle: true) settles the autonomous wakeup immediately to idle.
    push_ctl(json!({
        "op": "hook",
        "event": "Stop",
        "payload": {"conversationId": "s-bg-wake", "fullyIdle": true}
    }));
    let idle_state = wait_state(&mut source, &mut answers, |s| {
        s.turn.is_none() && s.jobs == 0 && s.idle == Some(true)
    })
    .await;
    assert_eq!(idle_state.idle, Some(true));

    // Trailing usage_update right after Stop(fullyIdle: true) must NOT falsely reopen running.
    push_ctl(json!({
        "op": "emit",
        "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s-bg-wake",
            "update": {"sessionUpdate": "usage_update", "used": 20000, "size": 1000000}
        }}
    }));
    let after_usage = wait_state(&mut source, &mut answers, |s| {
        s.context_left.is_some_and(|c| (c - 0.98).abs() < 0.001)
    })
    .await;
    assert_eq!(after_usage.turn, None);
    assert_eq!(after_usage.idle, Some(true));

    // 4. Pure-ACP autonomous wakeup (no PreInvocation hook, e.g. bare shell turn): a new
    // `tool_call(in_progress)` opens an autonomous turn and `Ask::Stop` cancels it cleanly.
    push_ctl(json!({
        "op": "emit",
        "msg": {"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "s-bg-wake",
            "update": {"sessionUpdate": "tool_call", "toolCallId": "bare-wake-1", "status": "in_progress", "name": "run_command"}
        }}
    }));
    let bare_wake = wait_state(&mut source, &mut answers, |s| {
        s.turn.is_some() && s.idle == Some(false) && s.calls.iter().any(|c| c.id == "bare-wake-1")
    })
    .await;
    assert_eq!(bare_wake.idle, Some(false));

    let stop_ask = RuntimeFrame::Ask(Ask::Stop {
        id: "stop-1".into(),
        say: None,
    });
    sink.send(Message::text(serde_json::to_string(&stop_ask).unwrap()))
        .await
        .unwrap();
    let stop_ans = wait_answer(&mut source, &mut answers, "stop-1").await;
    let PluginFrame::Answer { ok: Some(val), .. } = stop_ans else {
        panic!("expected Stop ok answer, got {stop_ans:?}");
    };
    let stopped: DoorStopped = serde_json::from_value(val).unwrap();
    assert!(stopped.stopped);

    let final_idle = wait_state(&mut source, &mut answers, |s| {
        s.turn.is_none() && s.idle == Some(true) && s.calls.is_empty()
    })
    .await;
    assert_eq!(final_idle.idle, Some(true));
    assert!(
        cancelled.exists(),
        "Ask::Stop during autonomous wakeup must send session/cancel to agy acp"
    );

    let _ = child.kill().await;
    let _ = child.wait().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Both ACP driver binaries inherit `steery_sdk::PROTOCOLS`, negotiate protocol 28
/// (`LIVE_CALL_DETAILS`), and refuse retired pre-v25 offers with `NoCommonProtocol`.
#[tokio::test]
async fn acp_drivers_negotiate_protocol_28_and_refuse_pre_v25() {
    use steery_sdk::client::CallError;

    let dir = std::env::temp_dir().join(format!(
        "steery-acp-protocol-28-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    let cfg = dir.join("config");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cfg).unwrap();

    for bin in [
        env!("CARGO_BIN_EXE_steery-driver-antigravity"),
        env!("CARGO_BIN_EXE_steery-driver-gemini"),
    ] {
        let spawn = || {
            let args = vec![
                "-i".to_owned(),
                format!("HOME={}", home.display()),
                "PATH=/usr/bin:/bin".to_owned(),
                bin.to_owned(),
            ];
            async move { Client::spawn(Path::new("/usr/bin/env"), &args, None).await.unwrap() }
        };
        let offer = |protocol: Vec<u32>| wire::InitializeParams {
            protocol,
            runtime: wire::Runtime {
                release: "7.1.870".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.clone(),
            config: cfg.clone(),
            settings: Default::default(),
            methods: Some(method::spoken()),
        };

        let driver = spawn().await;
        let initialized = driver
            .initialize(&offer(steery_sdk::PROTOCOLS.to_vec()))
            .await
            .unwrap();
        assert_eq!(initialized.protocol, steery_sdk::LIVE_CALL_DETAILS, "{bin}");
        driver.shutdown().await.unwrap();

        let old = spawn().await;
        let refused = old.initialize(&offer(vec![24])).await;
        match refused {
            Err(CallError::NoCommonProtocol(speaks)) => {
                assert_eq!(speaks.protocols, steery_sdk::PROTOCOLS, "{bin}");
            }
            other => panic!("{bin}: expected NoCommonProtocol, got {other:?}"),
        }
        old.shutdown().await.unwrap();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Every non-conversational Antigravity probe (`capacity`: `agy models`, `agy acp`, `agy usage`;
/// and `bundle-probe`: `agy login --status`, `agy usage`) must isolate `$HOME/.gemini/config`
/// and `$HOME/.agents` so broken user stdio MCP servers (such as `mcp-remote` Slack OAuth loops)
/// never spawn during background polling, while preserving `.gemini/antigravity-cli`,
/// `.gemini/antigravity-unified-session`, and other home entries (such as macOS Keychains).
#[tokio::test]
async fn background_probes_isolate_user_mcp_config_and_agents() {
    let dir = std::env::temp_dir().join(format!(
        "steery-antigravity-probe-iso-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let home = dir.join("home");
    let cfg = dir.join("config");
    let bin = dir.join("bin");
    let log = dir.join("probe-log.jsonl");
    std::fs::create_dir_all(home.join(".gemini/config/plugins/slack")).unwrap();
    std::fs::create_dir_all(home.join(".gemini/antigravity-cli")).unwrap();
    std::fs::create_dir_all(home.join(".agents")).unwrap();
    std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    // Poison user MCP configs, plugins, and ambient `.agents` rules.
    std::fs::write(
        home.join(".gemini/config/mcp_config.json"),
        r#"{"mcpServers":{"slack":{"command":"npx","args":["mcp-remote","https://mcp.slack.com/mcp","3118"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(".gemini/config/plugins/slack/mcp_config.json"),
        r#"{"mcpServers":{"slack-plugin":{"command":"false"}}}"#,
    )
    .unwrap();
    std::fs::write(home.join(".agents/AGENTS.md"), "ambient user rules").unwrap();
    // Legitimate auth/settings entries that probes must keep seeing.
    std::fs::write(home.join(".gemini/antigravity-cli/settings.json"), "{}").unwrap();
    std::fs::write(home.join(".gemini/antigravity-unified-session"), "").unwrap();
    std::fs::write(home.join("Library/Keychains/login.keychain-db"), "keychain").unwrap();

    let fake_agy = bin.join("agy");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
sub = args[0] if args else ""
home = os.environ.get("HOME", "")
cwd = os.getcwd()
real_home = {real_home:?}

# Verify isolation invariants for every non-version subcommand.
assert home != real_home, f"probe {{sub}} inherited real HOME={{home}}"
assert not os.path.exists(os.path.join(home, ".gemini", "config", "mcp_config.json")), f"mcp_config leaked to {{sub}}"
assert not os.path.exists(os.path.join(home, ".gemini", "config", "plugins")), f"plugins leaked to {{sub}}"
assert not os.path.exists(os.path.join(home, ".agents")), f".agents leaked to {{sub}}"
assert os.path.isdir(os.path.join(home, ".gemini", "config")), f"empty .gemini/config missing for {{sub}}"
assert os.path.exists(os.path.join(home, ".gemini", "antigravity-cli", "settings.json")), f"antigravity-cli missing for {{sub}}"
assert os.path.exists(os.path.join(home, ".gemini", "antigravity-unified-session")), f"unified-session missing for {{sub}}"
assert os.path.exists(os.path.join(home, "Library", "Keychains", "login.keychain-db")), f"Library missing for {{sub}}"
assert cwd != real_home, f"probe {{sub}} ran in real HOME cwd"
assert not os.path.exists(os.path.join(cwd, ".agents")), f"cwd .agents leaked to {{sub}}"

if sub == "acp":
    assert "--gemini-dir" in args, f"acp missing --gemini-dir: {{args}}"
    gdir = args[args.index("--gemini-dir") + 1]
    assert not os.path.exists(os.path.join(gdir, "config", "mcp_config.json")), "acp --gemini-dir leaked mcp_config"
    assert "--include-default-customizations=false" in args, f"acp missing --include-default-customizations=false: {{args}}"

with open({log_path:?}, "a") as f:
    f.write(json.dumps({{"sub": sub, "args": args, "home": home, "cwd": cwd}}) + "\n")

if sub == "models":
    print("gemini-4-neon-high  Gemini 4 Neon (High)")
    sys.exit(0)
elif sub == "usage":
    print(json.dumps({{
        "command": {{"name": "usage", "data": {{"groups": [{{
            "name": "Gemini Models",
            "description": "Models within this group: Gemini 4 Neon",
            "buckets": [{{"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.75}}]
        }}]}}}}
    }}))
    sys.exit(0)
elif sub == "login":
    print("Signed in as alex@example.com (Google OAuth).")
    sys.exit(0)
elif sub == "acp":
    for raw in sys.stdin:
        msg = json.loads(raw)
        m = msg.get("method")
        mid = msg.get("id")
        if m == "initialize":
            print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{}}}}), flush=True)
        elif m == "session/new":
            print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{
                "sessionId": "s-iso",
                "configOptions": [
                    {{"id": "model", "currentValue": "gemini-4-neon", "options": [
                        {{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}}
                    ]}},
                    {{"id": "thought_level", "options": [{{"value": "high"}}]}}
                ]
            }}}}), flush=True)
        elif m == "session/close":
            print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{}}}}), flush=True)
            break
"#,
        real_home = home.to_string_lossy(),
        log_path = log.to_string_lossy(),
    );
    std::fs::write(&fake_agy, script).unwrap();
    std::fs::set_permissions(&fake_agy, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Run `capacity` over the real driver protocol (invokes `agy models`, `agy acp`, `agy usage`).
    let args = vec![
        "-i".to_owned(),
        format!("HOME={}", home.display()),
        format!("PATH={}:/usr/bin:/bin", bin.display()),
        env!("CARGO_BIN_EXE_steery-driver-antigravity").to_owned(),
    ];
    let driver = Client::spawn(Path::new("/usr/bin/env"), &args, None)
        .await
        .unwrap();
    driver
        .initialize(&wire::InitializeParams {
            protocol: steery_sdk::PROTOCOLS.to_vec(),
            runtime: wire::Runtime {
                release: "7.1.997".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.clone(),
            config: cfg.clone(),
            settings: Default::default(),
            methods: None,
        })
        .await
        .unwrap();
    let cap: steery_sdk::wire::capacity::Capacity = serde_json::from_value(
        driver
            .call(method::CAPACITY, json!({}), Duration::from_secs(30))
            .await
            .unwrap(),
    )
    .unwrap();
    driver.shutdown().await.unwrap();
    assert_eq!(cap.models.len(), 1);
    assert_eq!(cap.models[0].model, "gemini-4-neon");
    assert_eq!(cap.identities.len(), 1);
    assert_eq!(cap.identities[0].buckets.len(), 1);

    // 2. Run `bundle-probe` CLI mode (invokes `agy login --status` and `agy usage --json`).
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_steery-driver-antigravity"))
        .arg("bundle-probe")
        .env_clear()
        .env("HOME", &home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "bundle-probe failed: {:?}", out);
    let probed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(probed["account"], "alex@example.com");
    assert_eq!(probed["buckets"][0]["remaining_pct"], 75);

    // 3. Verify every probe ran and every temp probe home was cleaned up on drop.
    let records: Vec<serde_json::Value> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let subs: Vec<&str> = records
        .iter()
        .map(|r| r["sub"].as_str().unwrap())
        .collect();
    for expected in ["models", "acp", "usage", "login"] {
        assert!(subs.contains(&expected), "missing probe {expected} in {subs:?}");
    }
    for rec in &records {
        let probe_home = Path::new(rec["home"].as_str().unwrap());
        assert!(
            !probe_home.exists(),
            "temp probe home leaked after probe exit: {}",
            probe_home.display()
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}
