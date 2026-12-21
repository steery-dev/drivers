//! End-to-end tests for Codex managed tool escalation mediation:
//! 1. Direct JSON-RPC `ServerRequest` forwarding (`item/commandExecution/requestApproval`,
//!    `item/permissions/requestApproval`, `item/fileChange/requestApproval`) via `<hook> <method>`
//!    with clean fail-closed decline when hook transport is missing or failing (never `-32601`).
//! 2. Live `codex app-server --enable network_proxy` (when `codex` is installed on host) against
//!    a zero-spend local mock OpenAI Responses SSE server proving:
//!    - network-isolated `permissions.steery-cli` turn with untrusted hooks / isolated `CODEX_HOME`
//!    - escalated network command (`curl`) mediated cleanly via `--hook` (no `approval request failed`)
//!    - non-Git GUI command (`osascript` on macOS) denied cleanly then approved once via `--hook`

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::process::Command;

/// Fake `codex app-server` that emits `item/commandExecution/requestApproval` and
/// `item/permissions/requestApproval` server requests and records the exact JSON-RPC replies.
const FAKE_ESCALATION_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys

log_path = os.environ["FAKE_CODEX_LOG"]
mode = os.environ.get("FAKE_CODEX_MODE", "both")

def log(obj):
    with open(log_path, "a") as f:
        f.write(json.dumps(obj) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params")

    if method is None and req_id is not None:
        log({"reply_id": req_id, "result": msg.get("result"), "error": msg.get("error")})
        if req_id == "srv-cmd-1" and mode == "both":
            send({
                "jsonrpc": "2.0",
                "id": "srv-perm-1",
                "method": "item/permissions/requestApproval",
                "params": {
                    "threadId": "0194b1e8-2222-7000-8000-000000000001",
                    "itemId": "call_perm_1",
                    "permissions": {"network": {"enabled": True}},
                    "reason": "fetch remote ref"
                }
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "turn/completed",
                "params": {
                    "threadId": "0194b1e8-2222-7000-8000-000000000001",
                    "turn": {"id": "turn-1", "status": "completed"}
                }
            })
        continue

    log({"method": method, "params": params})
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"userAgent": "fake/0.179.0"}})
    elif method == "initialized":
        continue
    elif method == "config/read":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "config": {
                    "sandbox_mode": None,
                    "default_permissions": None,
                    "sandbox_workspace_write": None,
                    "permissions": None,
                    "mcp_servers": {},
                    "features": {"network_proxy": True}
                }
            }
        })
    elif method == "thread/start":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "thread": {"id": "0194b1e8-2222-7000-8000-000000000001"},
                "activePermissionProfile": {"id": "steery-cli"},
                "sandbox": {"type": "workspaceWrite"}
            }
        })
    elif method == "turn/start":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"turn": {"id": "turn-1"}}})
        send({
            "jsonrpc": "2.0",
            "id": "srv-cmd-1",
            "method": "item/commandExecution/requestApproval",
            "params": {
                "threadId": "0194b1e8-2222-7000-8000-000000000001",
                "itemId": "call_cmd_1",
                "command": "osascript -e 'return \"gui-ok\"'",
                "reason": "run AppleScript GUI probe"
            }
        })
    else:
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
"#;

fn make_temp(tag: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/cx-esc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn spawn_dummy_cli_socket(dir: &Path) -> tokio::task::JoinHandle<()> {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let sock = dir.join("cli.sock");
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                        .await;
                });
            }
        }
    })
}

fn write_minimal_mcp(config: &Path) {
    let codex_cfg = config.join("codex");
    std::fs::create_dir_all(&codex_cfg).unwrap();
    std::fs::write(
        codex_cfg.join("mcp.json"),
        json!({"url": "http://127.0.0.1:9/mcp", "http_headers": {}}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn direct_server_requests_mediate_via_hook_and_fail_closed_without_32601() {
    let root = make_temp("fake");
    let work = root.join("work");
    let config = root.join("cfg");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    write_minimal_mcp(&config);
    let _cli_sock = spawn_dummy_cli_socket(&config);

    let fake_codex = root.join("fake-codex");
    write_executable(&fake_codex, FAKE_ESCALATION_CODEX);

    // 1. Mediated through `<steery_config>/codex/hook` (accept command + bounded turn permissions).
    let hook_log = root.join("hook.log");
    let hook_script = root.join("mock-hook.py");
    write_executable(
        &hook_script,
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
event = sys.argv[1]
doc = json.loads(sys.stdin.read() or "{{}}")
with open({hook_log:?}, "a") as f:
    f.write(json.dumps({{"event": event, "doc": doc}}) + "\n")
if event == "item/commandExecution/requestApproval":
    print(json.dumps({{"decision": "accept"}}))
elif event == "item/permissions/requestApproval":
    print(json.dumps({{"permissions": doc.get("permissions", {{}}), "scope": "turn"}}))
"#,
            hook_log = hook_log.to_str().unwrap()
        ),
    );
    std::fs::write(config.join("codex/hook"), hook_script.to_str().unwrap()).unwrap();

    let codex_log = root.join("codex-mediated.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_steery-driver-codex"))
        .args([
            "turn",
            "--codex",
            fake_codex.to_str().unwrap(),
            "new",
            "--steery-config",
            config.to_str().unwrap(),
        ])
        .current_dir(&work)
        .env("FAKE_CODEX_LOG", &codex_log)
        .env("FAKE_CODEX_MODE", "both")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"run gui check")
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "mediated turn failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let events: Vec<Value> = std::fs::read_to_string(&codex_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Verify approvals_reviewer = "user" pinned on thread/start.
    let thread_start = events
        .iter()
        .find(|e| e.get("method").and_then(Value::as_str) == Some("thread/start"))
        .expect("thread/start logged");
    assert_eq!(
        thread_start.pointer("/params/config/approvals_reviewer"),
        Some(&json!("user"))
    );
    // Verify both server requests received valid JSON-RPC results (zero -32601 errors).
    let cmd_reply = events
        .iter()
        .find(|e| e.get("reply_id") == Some(&json!("srv-cmd-1")))
        .expect("command approval reply");
    assert_eq!(cmd_reply["error"], Value::Null);
    assert_eq!(cmd_reply["result"], json!({"decision": "accept"}));

    let perm_reply = events
        .iter()
        .find(|e| e.get("reply_id") == Some(&json!("srv-perm-1")))
        .expect("permissions approval reply");
    assert_eq!(perm_reply["error"], Value::Null);
    assert_eq!(
        perm_reply["result"],
        json!({"permissions": {"network": {"enabled": true}}, "scope": "turn"})
    );

    // Verify hook received cwd fallback even when ServerRequest omitted cwd.
    let hook_events: Vec<Value> = std::fs::read_to_string(&hook_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(hook_events.len(), 2);
    assert_eq!(
        hook_events[0]["event"],
        json!("item/commandExecution/requestApproval")
    );
    assert!(hook_events[0]["doc"]["cwd"].as_str().unwrap().ends_with("/work"));

    // 2. Missing hook transport -> clean fail-closed decline (NEVER -32601).
    let _ = std::fs::remove_file(config.join("codex/hook"));
    let codex_log_missing = root.join("codex-missing-hook.log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_steery-driver-codex"))
        .args([
            "turn",
            "--codex",
            fake_codex.to_str().unwrap(),
            "new",
            "--steery-config",
            config.to_str().unwrap(),
        ])
        .current_dir(&work)
        .env("FAKE_CODEX_LOG", &codex_log_missing)
        .env("FAKE_CODEX_MODE", "single")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"run gui check without hook")
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(out.status.success());

    let missing_events: Vec<Value> = std::fs::read_to_string(&codex_log_missing)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let missing_reply = missing_events
        .iter()
        .find(|e| e.get("reply_id") == Some(&json!("srv-cmd-1")))
        .expect("missing hook decline reply");
    assert_eq!(missing_reply["error"], Value::Null);
    assert_eq!(missing_reply["result"], json!({"decision": "decline"}));

    let _ = std::fs::remove_dir_all(&root);
}

/// Live end-to-end test against the real installed `codex` binary (skipped if `codex` is not
/// installed on PATH) using a local zero-spend mock OpenAI Responses SSE server.
/// Proves that an escalated network command (`curl`) AND a non-Git GUI command (`osascript` on
/// macOS) succeed cleanly under `permissions.steery-cli` with untrusted/absent `hooks.json`
/// instead of failing with `approval request failed`.
#[tokio::test]
async fn live_codex_escalates_network_and_gui_via_driver_hook() {
    let Some(codex_bin) = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|p| p.join("codex"))
            .find(|p| p.is_file())
    }) else {
        return;
    };

    let root = make_temp("live");
    let work = root.join("work");
    let config = root.join("cfg");
    let codex_home = root.join("ch");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&codex_home).unwrap();
    write_minimal_mcp(&config);
    let _cli_sock = spawn_dummy_cli_socket(&config);

    // Local HTTP target proving escalated network command succeeds once approved.
    let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = target_listener.local_addr().unwrap().port();
    let _target = tokio::spawn(async move {
        loop {
            if let Ok((mut stream, _)) = target_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf).await;
                    let body = "ESCALATED_NET_OK";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        }
    });

    // Zero-spend deterministic OpenAI Responses SSE server driving real `codex` through:
    // call 1: escalated `curl` to local HTTP target
    // call 2: escalated non-Git GUI `osascript` (macOS) or `printf gui-ok`
    // call 3: final assistant text echoing both tool outputs.
    let sse_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sse_port = sse_listener.local_addr().unwrap().port();
    let gui_cmd = if cfg!(target_os = "macos") {
        "osascript -e 'return \"GUI_OK\"'".to_owned()
    } else {
        "printf GUI_OK".to_owned()
    };
    let net_cmd = format!("curl -fsS http://127.0.0.1:{target_port}/probe");
    let turn_counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_outputs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let observed_clone = observed_outputs.clone();
    let _sse = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = sse_listener.accept().await else {
                break;
            };
            let step = turn_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let net_cmd = net_cmd.clone();
            let gui_cmd = gui_cmd.clone();
            let observed = observed_clone.clone();
            tokio::spawn(async move {
                // Read HTTP headers + body.
                let mut req = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = None;
                let mut header_end = None;
                while let Ok(n) = stream.read(&mut tmp).await {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let hdr = String::from_utf8_lossy(&req[..pos]);
                        for line in hdr.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse::<usize>().ok();
                            }
                        }
                    }
                    if let (Some(end), Some(len)) = (header_end, content_len)
                        && req.len() >= end + len
                    {
                        break;
                    }
                }
                if let Some(end) = header_end {
                    let body_str = String::from_utf8_lossy(&req[end..]).into_owned();
                    observed.lock().unwrap().push(body_str);
                }

                let sse_body = match step {
                    0 => {
                        let args = json!({
                            "cmd": net_cmd,
                            "sandbox_permissions": "require_escalated",
                            "justification": "probe escalated network access"
                        })
                        .to_string();
                        let item = json!({
                            "type": "function_call",
                            "id": "fc_1",
                            "call_id": "call_net_1",
                            "name": "exec_command",
                            "arguments": args
                        });
                        format!(
                            "event: response.created\ndata: {}\n\n\
                             event: response.output_item.done\ndata: {}\n\n\
                             event: response.completed\ndata: {}\n\n",
                            json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}}),
                            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                            json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed", "output": [item]}}),
                        )
                    }
                    1 => {
                        let args = json!({
                            "cmd": gui_cmd,
                            "sandbox_permissions": "require_escalated",
                            "justification": "probe non-Git GUI command"
                        })
                        .to_string();
                        let item = json!({
                            "type": "function_call",
                            "id": "fc_2",
                            "call_id": "call_gui_1",
                            "name": "exec_command",
                            "arguments": args
                        });
                        format!(
                            "event: response.created\ndata: {}\n\n\
                             event: response.output_item.done\ndata: {}\n\n\
                             event: response.completed\ndata: {}\n\n",
                            json!({"type": "response.created", "response": {"id": "resp_2", "status": "in_progress"}}),
                            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                            json!({"type": "response.completed", "response": {"id": "resp_2", "status": "completed", "output": [item]}}),
                        )
                    }
                    _ => {
                        let item = json!({
                            "type": "message",
                            "id": "msg_1",
                            "role": "assistant",
                            "status": "completed",
                            "content": [{"type": "output_text", "text": "DONE"}]
                        });
                        format!(
                            "event: response.created\ndata: {}\n\n\
                             event: response.output_item.done\ndata: {}\n\n\
                             event: response.completed\ndata: {}\n\n",
                            json!({"type": "response.created", "response": {"id": "resp_3", "status": "in_progress"}}),
                            json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                            json!({"type": "response.completed", "response": {"id": "resp_3", "status": "completed", "output": [item]}}),
                        )
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse_body.len(),
                    sse_body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    // Isolated CODEX_HOME with NO hooks.json at all (simulating untrusted hooks / bundle overlay).
    std::fs::write(
        codex_home.join("config.toml"),
        format!(
            r#"model = "gpt-5.4"
model_provider = "mock"

[model_providers.mock]
name = "Mock"
base_url = "http://127.0.0.1:{sse_port}/v1"
wire_api = "responses"
"#
        ),
    )
    .unwrap();

    let hook_log = root.join("live-hook.log");
    let hook_script = root.join("live-hook.py");
    write_executable(
        &hook_script,
        &format!(
            r#"#!/usr/bin/env python3
import json, sys
event = sys.argv[1]
doc = json.loads(sys.stdin.read() or "{{}}")
with open({hook_log:?}, "a") as f:
    f.write(json.dumps({{"event": event, "doc": doc}}) + "\n")
print(json.dumps({{"decision": "accept"}}))
"#,
            hook_log = hook_log.to_str().unwrap()
        ),
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_steery-driver-codex"))
        .args([
            "turn",
            "--codex",
            codex_bin.to_str().unwrap(),
            "new",
            "--steery-config",
            config.to_str().unwrap(),
            "--hook",
            hook_script.to_str().unwrap(),
        ])
        .current_dir(&work)
        .env("CODEX_HOME", &codex_home)
        .env("OPENAI_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"probe network and gui escalation")
        .await
        .unwrap();
    let out = tokio::time::timeout(Duration::from_secs(45), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "live codex turn failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let hook_calls: Vec<Value> = std::fs::read_to_string(&hook_log)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        hook_calls.len(),
        2,
        "expected both network and GUI escalations to hit driver hook: {hook_calls:?}"
    );
    assert_eq!(
        hook_calls[0]["event"],
        json!("item/commandExecution/requestApproval")
    );
    assert_eq!(
        hook_calls[1]["event"],
        json!("item/commandExecution/requestApproval")
    );

    // Confirm the real Codex process actually executed BOTH escalated commands and fed their
    // real stdout (`ESCALATED_NET_OK` and `GUI_OK`) back into the model's Responses API input,
    // with ZERO `approval request failed` errors!
    let all_requests = observed_outputs.lock().unwrap().join("\n");
    assert!(
        !all_requests.contains("approval request failed"),
        "unexpected approval request failed in live codex trace"
    );
    assert!(
        all_requests.contains("ESCALATED_NET_OK"),
        "missing escalated network output in live codex trace: {all_requests}"
    );
    assert!(
        all_requests.contains("GUI_OK"),
        "missing escalated GUI output in live codex trace: {all_requests}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
