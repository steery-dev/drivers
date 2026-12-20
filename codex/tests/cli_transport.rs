//! End-to-end test for managed Codex CLI transport gating:
//! - `runtime-minimum` (>= 7.1.762) and driver-level runtime mismatch refusal on `start`
//! - `setup/plan` never restores broad unsandboxed CLI rules
//! - default sandboxed managed turns refuse launch on missing, stale, or unsafe `cli.sock`
//!   and when `network_proxy` is disabled, before `thread/start`
//! - explicit user sandbox settings stay preserved even when `cli.sock` is absent
//! - live private `cli.sock` applies `permissions.steery-cli` and serves sandboxed CLI reads
//!   while keeping sibling sockets blocked

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::{CallError, Client};
use steery_sdk::wire::harness::{Act, Bare, BareTools, Setup, Start};
use steery_sdk::{method, wire};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::process::Command;

/// Fake `codex` binary that speaks `app-server` JSON-RPC 2.0 and logs every argv + RPC call.
const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, sys

log_path = os.environ.get("FAKE_CODEX_LOG")
if log_path:
    with open(log_path, "a") as log:
        log.write(json.dumps({"argv": sys.argv[1:]}) + "\n")

if "app-server" not in sys.argv[1:]:
    if "--version" in sys.argv[1:]:
        print("codex-cli 0.179.0")
        sys.exit(0)
    sys.exit(0)

config_json = json.loads(os.environ.get("FAKE_CODEX_CONFIG", "{}"))
has_net_proxy = "--enable" in sys.argv[1:] and "network_proxy" in sys.argv[1:]
default_features = {"network_proxy": has_net_proxy}
if "features" in config_json:
    default_features.update(config_json["features"])
config_resp = {
    "sandbox_mode": config_json.get("sandbox_mode"),
    "default_permissions": config_json.get("default_permissions"),
    "sandbox_workspace_write": config_json.get("sandbox_workspace_write"),
    "permissions": config_json.get("permissions"),
    "mcp_servers": {},
    "features": default_features,
}

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params")
    if log_path:
        with open(log_path, "a") as log:
            log.write(json.dumps({"method": method, "params": params}) + "\n")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"userAgent": "fake/0.179.0"}}
    elif method == "initialized":
        continue
    elif method == "config/read":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"config": config_resp}}
    elif method == "thread/start":
        result = {"thread": {"id": "0194b1e8-1111-7000-8000-000000000001"}}
        if isinstance(params, dict) and params.get("permissions") == "steery-cli":
            result["activePermissionProfile"] = {"id": "steery-cli"}
            result["sandbox"] = {"type": "workspaceWrite"}
        resp = {"jsonrpc": "2.0", "id": req_id, "result": result}
    elif method == "turn/start":
        turn_id = "turn-1"
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req_id, "result": {"turn": {"id": turn_id}}}) + "\n")
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0",
            "method": "turn/completed",
            "params": {"threadId": "0194b1e8-1111-7000-8000-000000000001", "turn": {"id": turn_id, "status": "completed"}}
        }) + "\n")
        sys.stdout.flush()
        continue
    else:
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;

async fn spawn_driver(home: &Path, config: &Path, path: &str, release: &str) -> Client {
    let client = Client::spawn(
        Path::new("/usr/bin/env"),
        &[
            "-i".into(),
            format!("HOME={}", home.display()),
            format!("CODEX_HOME={}", home.join(".codex").display()),
            format!("PATH={path}"),
            env!("CARGO_BIN_EXE_steery-driver-codex").into(),
        ],
        None,
    )
    .await
    .unwrap();
    let offered = wire::InitializeParams {
        protocol: vec![23, 24, 25, 26, 27],
        runtime: wire::Runtime {
            release: release.into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        home: home.to_owned(),
        config: config.to_owned(),
        settings: Default::default(),
        methods: None,
    };
    assert_eq!(client.initialize(&offered).await.unwrap().protocol, 27);
    client
}

fn spawn_http_unix_server(path: &Path, body: &'static str) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if let Ok(n) = stream.read(&mut buf).await
                    && n > 0
                {
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                }
            });
        }
    })
}

async fn run_turn(
    argv: &[String],
    cwd: &Path,
    home: &Path,
    log: &Path,
    config_override: Value,
) -> (std::process::Output, Vec<Value>) {
    let _ = std::fs::remove_file(log);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(cwd)
        .env("HOME", home)
        .env("CODEX_HOME", home.join(".codex"))
        .env("FAKE_CODEX_LOG", log)
        .env("FAKE_CODEX_CONFIG", config_override.to_string())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"ping").await.unwrap();
    drop(stdin);
    let output = child.wait_with_output().await.unwrap();
    let events = std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (output, events)
}

fn write_mcp_stage(config: &Path) {
    let codex_dir = config.join("codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("mcp.json"),
        r#"{"url":"http://127.0.0.1:7777/mcp","http_headers":{"Steery-Harness":"codex"}}"#,
    )
    .unwrap();
}

fn find_real_codex() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let installed = home.as_ref().map(|h| h.join(".local/bin"));
    steery_driver_common::program::newest("codex", installed.as_deref())
}

#[tokio::test]
async fn managed_codex_gates_on_runtime_minimum_and_working_cli_socket() {
    // 1. Single source of truth: runtime-minimum at repo root is >= 7.1.762.
    let manifest_min = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../runtime-minimum"))
        .unwrap();
    let manifest_min = manifest_min.trim();
    assert_eq!(manifest_min, steery_driver_common::program::runtime_minimum());
    let parsed_min = steery_driver_common::program::release_within(manifest_min).unwrap();
    assert!(parsed_min >= (7, 1, 762), "runtime-minimum was {manifest_min}");

    // Keep temp path short so Unix socket sun_path fits on macOS (<= 104 bytes).
    let root = PathBuf::from(format!("/tmp/scx-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    let work = root.join("w");
    let turn_dir = root.join("t");
    let config = root.join("c");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&turn_dir).unwrap();
    std::fs::create_dir_all(root.join(".codex")).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    write_mcp_stage(&config);

    let fake = bin.join("codex");
    std::fs::write(&fake, FAKE_CODEX).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path_env = format!("{}:/usr/bin:/bin", bin.display());

    // 2. Runtime mismatch: runtime 7.1.761 is refused before launching a managed turn.
    let old_driver = spawn_driver(&root, &config, &path_env, "7.1.761+gdeadbeef0000").await;
    let managed_start = Start {
        act: Act::New,
        external_id: None,
        cwd: work.clone(),
        folder: turn_dir.clone(),
        worktree: false,
        model: None,
        thinking: None,
        bare: None,
        reads: Vec::new(),
        session_key: None,
    };
    let err = old_driver
        .call(method::START, serde_json::to_value(&managed_start).unwrap(), Duration::from_secs(10))
        .await
        .unwrap_err();
    match err {
        CallError::Refused(outcome) => {
            assert_eq!(outcome.word, steery_sdk::refusal::Word::StartFailed);
            let detail = format!("{outcome:?}");
            assert!(
                detail.contains("7.1.761") && detail.contains(manifest_min),
                "{detail}"
            );
        }
        other => panic!("expected runtime mismatch refusal, got {other:?}"),
    }
    // Bare turns stay allowed on older runtimes.
    let bare_start = Start {
        bare: Some(Bare { system: "bare".into(), tools: BareTools::Shell }),
        ..managed_start.clone()
    };
    assert!(
        old_driver
            .call(method::START, serde_json::to_value(&bare_start).unwrap(), Duration::from_secs(10))
            .await
            .is_ok()
    );
    old_driver.shutdown().await.unwrap();

    // 3. Compatible runtime (runtime-minimum): setup/plan emits no broad CLI exemption, start produces argv.
    let compatible_release = format!("{manifest_min}+g256685b42878");
    let driver = spawn_driver(&root, &config, &path_env, &compatible_release).await;
    let setup = Setup {
        mcp_url: "http://127.0.0.1:7777/mcp".into(),
        timeout: 300,
        skill: "# steery".into(),
        hook: "/usr/local/bin/steery".into(),
        door: "ws://127.0.0.1:7777/door".into(),
        release: manifest_min.into(),
        trusts: Vec::new(),
        ask: Vec::new(),
    };
    let planned = driver
        .call(method::SETUP_PLAN, serde_json::to_value(&setup).unwrap(), Duration::from_secs(15))
        .await
        .unwrap();
    let planned_str = planned.to_string();
    assert!(!planned_str.contains(".rules"), "broad CLI exemption must never return: {planned_str}");
    assert!(!planned_str.contains("prefix_rule"), "broad CLI exemption must never return: {planned_str}");

    let launch: steery_sdk::wire::harness::Launch = serde_json::from_value(
        driver
            .call(method::START, serde_json::to_value(&managed_start).unwrap(), Duration::from_secs(10))
            .await
            .unwrap(),
    )
    .unwrap();
    driver.shutdown().await.unwrap();

    let log = root.join("codex.log");
    let cli_sock = config.join("cli.sock");

    // 4a. Missing cli.sock on default sandboxed managed turn fails clearly before thread/start.
    let (out, events) = run_turn(&launch.argv, &work, &root, &log, json!({})).await;
    assert!(!out.status.success(), "expected failure when cli.sock is missing");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("cli.sock") && stderr.contains(manifest_min), "{stderr}");
    assert!(!events.iter().any(|e| e.get("method") == Some(&json!("thread/start"))), "{events:?}");

    // 4b. Stale cli.sock (file exists 0600, no listener) fails clearly before thread/start.
    {
        let stale = UnixListener::bind(&cli_sock).unwrap();
        std::fs::set_permissions(&cli_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        drop(stale);
    }
    let (out, events) = run_turn(&launch.argv, &work, &root, &log, json!({})).await;
    assert!(!out.status.success(), "expected failure when cli.sock is stale");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not listening"), "{stderr}");
    assert!(!events.iter().any(|e| e.get("method") == Some(&json!("thread/start"))), "{events:?}");
    let _ = std::fs::remove_file(&cli_sock);

    // 4c. Explicit user sandbox setting stays preserved even when cli.sock is missing.
    let (out, events) = run_turn(
        &launch.argv,
        &work,
        &root,
        &log,
        json!({"sandbox_mode": "danger-full-access"}),
    )
    .await;
    assert!(out.status.success(), "explicit sandbox failed: {}", String::from_utf8_lossy(&out.stderr));
    let thread_start = events.iter().find(|e| e.get("method") == Some(&json!("thread/start"))).unwrap();
    assert!(thread_start.pointer("/params/permissions").is_none(), "{thread_start}");
    assert!(thread_start.pointer("/params/sandbox").is_none(), "{thread_start}");

    // 4d. Live cli.sock with unsafe permissions (0644) fails clearly before thread/start.
    let server_task = spawn_http_unix_server(&cli_sock, r#"{"kind":"ok","value":{"transport":"cli.sock"}}"#);
    std::fs::set_permissions(&cli_sock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (out, events) = run_turn(&launch.argv, &work, &root, &log, json!({})).await;
    assert!(!out.status.success(), "expected failure on 0644 cli.sock");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("unsafe ownership or permissions"), "{stderr}");
    assert!(!events.iter().any(|e| e.get("method") == Some(&json!("thread/start"))), "{events:?}");

    // 4e. Live 0600 cli.sock, but network_proxy disabled -> fails clearly before thread/start.
    std::fs::set_permissions(&cli_sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    let (out, events) = run_turn(
        &launch.argv,
        &work,
        &root,
        &log,
        json!({"features": {"network_proxy": false}}),
    )
    .await;
    assert!(!out.status.success(), "expected failure when network_proxy is disabled");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("network_proxy"), "{stderr}");
    assert!(!events.iter().any(|e| e.get("method") == Some(&json!("thread/start"))), "{events:?}");

    // 5. Happy path: live 0600 cli.sock + network_proxy -> steery-cli profile applied.
    let (out, events) = run_turn(&launch.argv, &work, &root, &log, json!({})).await;
    assert!(out.status.success(), "managed turn failed: {}", String::from_utf8_lossy(&out.stderr));
    let canonical_sock = cli_sock.canonicalize().unwrap();
    let canonical_str = canonical_sock.to_str().unwrap();
    let spawned_argv = events.iter().find_map(|e| e.get("argv")).unwrap().as_array().unwrap();
    assert!(
        spawned_argv.windows(2).any(|w| w == [json!("--enable"), json!("network_proxy")]),
        "{spawned_argv:?}"
    );
    let thread_start = events.iter().find(|e| e.get("method") == Some(&json!("thread/start"))).unwrap();
    assert_eq!(thread_start.pointer("/params/permissions"), Some(&json!("steery-cli")));
    assert!(thread_start.pointer("/params/sandbox").is_none());
    let profile = thread_start
        .pointer("/params/config/permissions.steery-cli")
        .expect("permissions.steery-cli");
    assert_eq!(profile.pointer("/network/domains"), Some(&json!({})));
    assert_eq!(profile.pointer("/network/allow_local_binding"), Some(&json!(false)));
    assert_eq!(profile.pointer("/network/allow_upstream_proxy"), Some(&json!(false)));
    assert_eq!(
        profile.pointer("/network/unix_sockets"),
        Some(&json!({ canonical_str: "allow" }))
    );

    // 6. Real OS sandbox read test when real `codex` is installed on this host:
    // apply the exact permissions.steery-cli profile emitted above and verify that
    // cli.sock succeeds while a sibling socket stays blocked.
    if let Some(real_codex) = find_real_codex() {
        let other_sock = config.join("other.sock");
        let other_task = spawn_http_unix_server(&other_sock, r#"{"kind":"ok","value":{"transport":"other"}}"#);
        let canonical_other = other_sock.canonicalize().unwrap();
        let sbx_home = root.join("sbx-codex");
        std::fs::create_dir_all(&sbx_home).unwrap();
        let toml_profile = format!(
            "[permissions.steery-cli.filesystem]\n\
             \":root\" = \"read\"\n\
             \":workspace_roots\" = \"write\"\n\
             \":tmpdir\" = \"write\"\n\
             \":slash_tmp\" = \"write\"\n\n\
             [permissions.steery-cli.network]\n\
             enabled = true\n\
             allow_local_binding = false\n\
             allow_upstream_proxy = false\n\
             domains = {{}}\n\n\
             [permissions.steery-cli.network.unix_sockets]\n\
             {canonical_str:?} = \"allow\"\n"
        );
        std::fs::write(sbx_home.join("config.toml"), toml_profile).unwrap();

        let allowed = Command::new(&real_codex)
            .args([
                "sandbox",
                "--enable",
                "network_proxy",
                "-P",
                "steery-cli",
                "-C",
                work.to_str().unwrap(),
                "--",
                "curl",
                "-sS",
                "--max-time",
                "3",
                "--unix-socket",
                canonical_str,
                "http://localhost/call",
            ])
            .env("CODEX_HOME", &sbx_home)
            .output()
            .await
            .unwrap();
        assert!(
            allowed.status.success(),
            "sandboxed cli.sock read failed: {}",
            String::from_utf8_lossy(&allowed.stderr)
        );
        let body: Value = serde_json::from_slice(&allowed.stdout).unwrap();
        assert_eq!(body, json!({"kind": "ok", "value": {"transport": "cli.sock"}}));

        let blocked = Command::new(&real_codex)
            .args([
                "sandbox",
                "--enable",
                "network_proxy",
                "-P",
                "steery-cli",
                "-C",
                work.to_str().unwrap(),
                "--",
                "curl",
                "-sS",
                "--max-time",
                "3",
                "--unix-socket",
                canonical_other.to_str().unwrap(),
                "http://localhost/call",
            ])
            .env("CODEX_HOME", &sbx_home)
            .output()
            .await
            .unwrap();
        assert!(
            !blocked.status.success(),
            "sibling socket unexpectedly reachable inside sandbox: {}",
            String::from_utf8_lossy(&blocked.stdout)
        );
        let blocked_external = Command::new(&real_codex)
            .args([
                "sandbox",
                "--enable",
                "network_proxy",
                "-P",
                "steery-cli",
                "-C",
                work.to_str().unwrap(),
                "--",
                "curl",
                "-sS",
                "--max-time",
                "3",
                "https://steery.dev/v1/health",
            ])
            .env("CODEX_HOME", &sbx_home)
            .output()
            .await
            .unwrap();
        assert!(
            !blocked_external.status.success(),
            "external HTTPS unexpectedly reachable inside sandbox: {}",
            String::from_utf8_lossy(&blocked_external.stdout)
        );
        eprintln!(
            "verified real codex sandbox at {}: cli.sock ok, sibling socket + external HTTPS blocked",
            real_codex.display()
        );
        other_task.abort();
    }

    server_task.abort();
    let _ = std::fs::remove_dir_all(&root);
}
