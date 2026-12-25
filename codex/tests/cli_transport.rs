//! End-to-end test for managed Codex launch without harness-layer sandboxes:
//! - `runtime-minimum` (>= 7.1.762) and driver-level runtime mismatch refusal on `start`
//! - `setup/plan` never restores broad unsandboxed CLI rules
//! - managed turns launch unrestricted (`sandbox: "danger-full-access"`, `approvalPolicy: "never"`)
//!   without `--enable network_proxy`, without `permissions.steery-cli`, and without requiring `cli.sock`
//! - managed turns override restrictive host `sandbox_mode` / `default_permissions` settings
//! - bare read-only turns keep `sandbox: "read-only"`
//! - real `codex app-server` (when installed) accepts `danger-full-access` + `approvalPolicy: "never"`
//!   and overrides a restrictive host `config.toml`

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::{CallError, Client};
use steery_sdk::wire::harness::{Act, Bare, BareTools, Setup, Start};
use steery_sdk::{method, wire};
use tokio::io::AsyncWriteExt;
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
    if "mcp" in sys.argv[1:] and "--json" in sys.argv[1:]:
        print("[]")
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
        protocol: steery_sdk::PROTOCOLS.to_vec(),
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
    assert_eq!(
        client.initialize(&offered).await.unwrap().protocol,
        steery_sdk::LIVE_CALL_DETAILS
    );
    client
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
    let bare_ro_start = Start {
        bare: Some(Bare { system: "bare".into(), tools: BareTools::None }),
        ..managed_start.clone()
    };
    let bare_ro_launch: steery_sdk::wire::harness::Launch = serde_json::from_value(
        driver
            .call(method::START, serde_json::to_value(&bare_ro_start).unwrap(), Duration::from_secs(10))
            .await
            .unwrap(),
    )
    .unwrap();
    driver.shutdown().await.unwrap();

    let log = root.join("codex.log");

    // 4a. Managed turn succeeds even without cli.sock or network_proxy, opening unrestricted.
    let (out, events) = run_turn(&launch.argv, &work, &root, &log, json!({})).await;
    assert!(out.status.success(), "managed turn failed: {}", String::from_utf8_lossy(&out.stderr));
    let spawned_argv = events.iter().find_map(|e| e.get("argv")).unwrap().as_array().unwrap();
    assert!(
        !spawned_argv.windows(2).any(|w| w == [json!("--enable"), json!("network_proxy")]),
        "managed turns must not enable network_proxy sandbox: {spawned_argv:?}"
    );
    let thread_start = events.iter().find(|e| e.get("method") == Some(&json!("thread/start"))).unwrap();
    assert_eq!(thread_start.pointer("/params/sandbox"), Some(&json!("danger-full-access")));
    assert_eq!(thread_start.pointer("/params/approvalPolicy"), Some(&json!("never")));
    assert!(thread_start.pointer("/params/permissions").is_none(), "{thread_start}");
    assert!(thread_start.pointer("/params/config/permissions.steery-cli").is_none(), "{thread_start}");

    // 4b. Restrictive host sandbox_mode / default_permissions are overridden on managed turns.
    let (out, events) = run_turn(
        &launch.argv,
        &work,
        &root,
        &log,
        json!({
            "sandbox_mode": "workspace-write",
            "default_permissions": "restricted",
            "features": {"network_proxy": false}
        }),
    )
    .await;
    assert!(out.status.success(), "override managed turn failed: {}", String::from_utf8_lossy(&out.stderr));
    let thread_start = events.iter().find(|e| e.get("method") == Some(&json!("thread/start"))).unwrap();
    assert_eq!(thread_start.pointer("/params/sandbox"), Some(&json!("danger-full-access")));
    assert_eq!(thread_start.pointer("/params/approvalPolicy"), Some(&json!("never")));
    assert!(thread_start.pointer("/params/permissions").is_none(), "{thread_start}");

    // 5. Bare read-only helper turns still keep `read-only` sandbox.
    let (out, events) = run_turn(&bare_ro_launch.argv, &work, &root, &log, json!({})).await;
    assert!(out.status.success(), "bare read-only turn failed: {}", String::from_utf8_lossy(&out.stderr));
    let thread_start = events.iter().find(|e| e.get("method") == Some(&json!("thread/start"))).unwrap();
    assert_eq!(thread_start.pointer("/params/sandbox"), Some(&json!("read-only")));

    // 6. Real `codex app-server` wire contract check when real `codex` is installed on this host:
    // verify `thread/start` with `sandbox: "danger-full-access"` and `approvalPolicy: "never"`
    // overrides a restrictive host `config.toml` and yields unrestricted execution.
    if let Some(real_codex) = find_real_codex() {
        let real_home = root.join("real-codex");
        std::fs::create_dir_all(&real_home).unwrap();
        std::fs::write(
            real_home.join("config.toml"),
            "sandbox_mode = \"workspace-write\"\napproval_policy = \"on-request\"\n",
        )
        .unwrap();
        let mut child = Command::new(&real_codex)
            .args([
                "--disable", "apps",
                "--disable", "plugins",
                "--disable", "remote_plugin",
                "--disable", "skill_mcp_dependency_install",
                "app-server",
            ])
            .env("CODEX_HOME", &real_home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn real codex app-server");
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        use tokio::io::AsyncBufReadExt as _;

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"clientInfo": {"name": "steery-test", "version": "0.1.0"}}
        });
        stdin.write_all(format!("{init}\n").as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        let _init_resp = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("initialize timeout")
            .unwrap()
            .expect("initialize eof");

        let initialized = json!({"jsonrpc": "2.0", "method": "initialized"});
        stdin.write_all(format!("{initialized}\n").as_bytes()).await.unwrap();

        let start_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "thread/start",
            "params": {
                "cwd": work.to_string_lossy(),
                "sandbox": "danger-full-access",
                "approvalPolicy": "never"
            }
        });
        stdin.write_all(format!("{start_req}\n").as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();

        let opened = tokio::time::timeout(Duration::from_secs(15), async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Ok(msg) = serde_json::from_str::<Value>(&line)
                    && msg.get("id") == Some(&json!(2))
                {
                    return msg;
                }
            }
            panic!("real codex app-server closed before answering thread/start");
        })
        .await
        .expect("thread/start timeout");

        assert!(opened.get("error").is_none(), "thread/start failed: {opened}");
        assert_eq!(
            opened.pointer("/result/sandbox/type"),
            Some(&json!("dangerFullAccess")),
            "expected dangerFullAccess sandbox: {opened}"
        );
        assert_eq!(
            opened.pointer("/result/approvalPolicy"),
            Some(&json!("never")),
            "expected never approvalPolicy: {opened}"
        );
        let _ = child.kill().await;
        eprintln!(
            "verified real codex app-server at {}: dangerFullAccess + approvalPolicy=never over restrictive config.toml",
            real_codex.display()
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
