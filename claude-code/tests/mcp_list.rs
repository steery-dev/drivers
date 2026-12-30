//! The driver, run as the runtime runs it, over standard input and output: `initialize`,
//! then `mcp/list` against a home of its own holding Claude Code's configuration, and
//! `hook/read` and `hook/answer` for Claude Code's hooks and Cursor's runs of them, each
//! secret spelled `SECRET`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::Client;
use steery_sdk::{method, wire};

/// `value` as the JSON file at `path`, its folders made.
fn write(path: &Path, value: Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value.to_string()).unwrap();
}

/// The driver, in an environment holding only `HOME`.
async fn start(home: &Path) -> Client {
    start_with(home, &[]).await
}

/// The driver, in an environment holding only `HOME` and `env`.
async fn start_with(home: &Path, env: &[&str]) -> Client {
    let mut argv = vec!["-i".into(), format!("HOME={}", home.display())];
    argv.extend(env.iter().map(|&var| var.to_owned()));
    argv.push(env!("CARGO_BIN_EXE_steery-driver-claude-code").into());
    Client::spawn(Path::new("/usr/bin/env"), &argv, None)
        .await
        .unwrap()
}

/// A port free on loopback, IPv4 and IPv6, where nothing listens: bound on both, then let go.
/// A socket held bound with no listener does not refuse on macOS: its kernel drops the
/// connect, which then reads `no answer`.
fn refused_port() -> u16 {
    use std::net::TcpListener;
    loop {
        let v4 = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = v4.local_addr().unwrap().port();
        if TcpListener::bind(format!("[::1]:{port}")).is_ok() {
            return port;
        }
    }
}

/// An HTTP server on loopback that answers each request `204`, and its port.
fn live_port() -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut head = [0; 4096];
            let _ = stream.read(&mut head);
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n");
        }
    });
    port
}

fn offer(protocol: Vec<u32>, home: &Path) -> wire::InitializeParams {
    wire::InitializeParams {
        protocol,
        runtime: wire::Runtime {
            release: "7.0.0".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        home: home.to_owned(),
        config: home.join(".config/steery"),
        settings: Default::default(),
        methods: None,
    }
}

/// What `method` answers with `params`, which names no secret.
async fn ask(client: &Client, method: &str, params: Value) -> Value {
    let raw = client
        .call(method, params, Duration::from_secs(30))
        .await
        .unwrap();
    assert!(!raw.to_string().contains("SECRET"), "{raw}");
    raw
}

async fn list(client: &Client, params: Value) -> Value {
    ask(client, method::MCP_LIST, params).await
}

/// Everywhere: the user-scope servers, an HTTP one by its bare URL and one over standard
/// input and output by its name alone, an entry Claude Code skips left out. In a trusted
/// folder, its local-scope server and the one `.mcp.json` server approved come first, and
/// the server the folder turns off is gone; in a folder never trusted, its own approval of
/// its `.mcp.json` counts for nothing. A runtime offering 3 alone gets the SDK's one answer
/// with every version Claude Code speaks. `models` at 23
/// says no road; at 24 each model says Claude Code's own, from its settings' `env`. Cursor runs
/// the hooks of Claude Code's settings under its own chat id, its sign-in token in the
/// hook's environment: none of its documents is a moment, and none is answered.
#[tokio::test]
async fn claude_code_lists_the_servers_a_conversation_loads_and_no_secret() {
    let home = std::env::temp_dir().join(format!("steery-claude-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let trusted: PathBuf = home.join("work/trusted");
    let untrusted: PathBuf = home.join("work/untrusted");
    write(
        &home.join(".claude.json"),
        json!({
            "mcpServers": {
                "tracker": {
                    "type": "http",
                    "url": "https://bot:SECRET@mcp.example.com/v1/mcp?token=SECRET#SECRET",
                    "headers": {"Authorization": "Bearer SECRET"},
                },
                "files": {"command": "npx", "args": ["--token", "SECRET"], "env": {"KEY": "SECRET"}},
                "untyped": {"url": "https://untyped.example.com/mcp"},
            },
            "projects": {
                trusted.to_str().unwrap(): {
                    "hasTrustDialogAccepted": true,
                    "mcpServers": {"local-db": {"type": "stdio", "command": "db", "env": {"PW": "SECRET"}}},
                    "disabledMcpServers": ["files"],
                },
            },
        }),
    );
    write(
        &home.join(".claude/settings.json"),
        json!({"disabledMcpjsonServers": ["rejected"]}),
    );
    let project = json!({"mcpServers": {
        "shared": {"type": "http", "url": "https://team.example.com/mcp", "headers": {"X-Key": "SECRET"}},
        "pending": {"type": "sse", "url": "https://pending.example.com/sse"},
        "rejected": {"type": "http", "url": "https://rejected.example.com/mcp"},
    }});
    write(&trusted.join(".mcp.json"), project.clone());
    write(
        &trusted.join(".claude/settings.local.json"),
        json!({"enabledMcpjsonServers": ["shared", "rejected"]}),
    );
    write(&untrusted.join(".mcp.json"), project);
    write(
        &untrusted.join(".claude/settings.local.json"),
        json!({"enableAllProjectMcpServers": true}),
    );

    let driver = start(&home).await;
    let initialized = driver
        .initialize(&offer(steery_sdk::PROTOCOLS.to_vec(), &home))
        .await
        .unwrap();
    assert_eq!(initialized.protocol, steery_sdk::LIVE_CALL_DETAILS);
    let methods = &initialized.harness.as_ref().unwrap().methods;
    assert_eq!(methods.get(method::CAPACITY), Some(&1), "{methods:?}");
    assert_eq!(
        methods.get(method::MCP_LIST),
        Some(&method::MCP_LIST_AMBIENT),
        "{methods:?}"
    );
    assert!(!methods.contains_key(method::MODELS) && !methods.contains_key(method::QUOTA));
    assert!(!initialized.harness.as_ref().unwrap().preset);
    let everywhere = list(&driver, json!({})).await;
    let user = json!([
        {"server": "files"},
        {"server": "tracker", "url": "https://mcp.example.com/v1/mcp"},
    ]);
    assert_eq!(everywhere["servers"], user);
    assert_eq!(everywhere["complete"], true);
    assert!(
        everywhere["watch"]
            .as_array()
            .unwrap()
            .contains(&json!(home.join(".claude.json")))
    );
    let in_trusted = list(&driver, json!({"cwd": trusted})).await;
    assert_eq!(
        in_trusted["servers"],
        json!([
            {"server": "local-db"},
            {"server": "shared", "url": "https://team.example.com/mcp"},
            {"server": "tracker", "url": "https://mcp.example.com/v1/mcp"},
        ])
    );
    let in_untrusted = list(&driver, json!({"cwd": untrusted})).await;
    assert_eq!(in_untrusted["servers"], user);
    assert!(everywhere.get("ambient").is_none());

    // When the runtime negotiates mcp/list v2 via `methods`, personal host-local MCP servers are
    // reported in `ambient`, leaving `servers` strictly for Steery-managed-reachable servers.
    let v2 = start(&home).await;
    let mut v2_offer = offer(vec![27], &home);
    v2_offer.methods = Some(method::spoken());
    v2.initialize(&v2_offer).await.unwrap();
    assert_eq!(v2.agreed(method::MCP_LIST), Some(method::MCP_LIST_AMBIENT));
    let v2_listed = list(&v2, json!({})).await;
    assert_eq!(v2_listed["servers"], json!([]));
    assert_eq!(v2_listed["ambient"], user);

    // When Steery's staged `<config>/claude-code/mcp.json` exists, v2 reports `steery` in
    // `servers` while keeping host-local servers in `ambient`.
    write(
        &home.join(".config/steery/claude-code/mcp.json"),
        json!({"mcpServers": {"steery": {"type": "http", "url": "http://127.0.0.1:7777/mcp?token=SECRET"}}}),
    );
    let v2_staged = list(&v2, json!({})).await;
    assert_eq!(
        v2_staged["servers"],
        json!([{"server": "steery", "url": "http://127.0.0.1:7777/mcp"}])
    );
    assert_eq!(v2_staged["ambient"], user);
    v2.shutdown().await.unwrap();

    // The runtime hands a hook only the variables its entry names: Cursor's version, never
    // its sign-in token.
    for hook in &initialized.harness.unwrap().hooks {
        let cursors: Vec<&str> = hook
            .env
            .iter()
            .map(String::as_str)
            .filter(|name| name.starts_with("CURSOR_"))
            .collect();
        assert_eq!(cursors, ["CURSOR_VERSION"], "{}", hook.event);
    }
    // Documents in the shapes Claude Code and cursor-agent 2026.07.01 hand a hook.
    let claude_start = json!({
        "session_id": "c1",
        "transcript_path": home.join(".claude/projects/-work/c1.jsonl"),
        "cwd": trusted,
        "hook_event_name": "SessionStart",
        "source": "startup",
    });
    let claude_call = json!({
        "session_id": "c1",
        "cwd": trusted,
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": "/work/a.rs"},
        "tool_use_id": "toolu_1",
    });
    let cursor_start = json!({
        "conversation_id": "k1",
        "generation_id": "k1",
        "model": "default",
        "is_background_agent": false,
        "session_id": "k1",
        "hook_event_name": "sessionStart",
        "cursor_version": "2026.07.01-41b2de7",
        "workspace_roots": [trusted],
        "user_email": "person@example.com",
        "transcript_path": null,
    });
    let cursor_call = json!({
        "conversation_id": "k1",
        "generation_id": "k1",
        "model": "default",
        "tool_name": "Read",
        "tool_input": {"file_path": "/work/a.rs"},
        "tool_use_id": "call-1",
        "session_id": "k1",
        "hook_event_name": "preToolUse",
        "cursor_version": "2026.07.01-41b2de7",
        "workspace_roots": [trusted],
        "user_email": "person@example.com",
        "transcript_path": null,
    });
    // A Cursor document without its version is still told apart by the hook's environment.
    let mut bare_call = cursor_call.clone();
    bare_call.as_object_mut().unwrap().remove("cursor_version");
    let cursor_env =
        json!({"CURSOR_VERSION": "2026.07.01-41b2de7", "CURSOR_ACCESS_TOKEN": "SECRET"});

    let read = |event: &str, document: &Value, env: &Value| json!({"event": event, "document": document.to_string(), "env": env});
    let started = ask(
        &driver,
        method::HOOK_READ,
        read("SessionStart", &claude_start, &json!({})),
    )
    .await;
    assert_eq!(started["moment"]["external_id"], "c1");
    for (event, document, env) in [
        ("SessionStart", &cursor_start, json!({})),
        ("PreToolUse", &cursor_call, json!({})),
        ("PreToolUse", &bare_call, cursor_env.clone()),
    ] {
        let read = ask(&driver, method::HOOK_READ, read(event, document, &env)).await;
        assert_eq!(read, json!({}), "{event}");
    }

    let answer = |event: &str, document: &Value, env: &Value, answer: Value| json!({"event": event, "document": document.to_string(), "env": env, "answer": answer});
    let deny = || json!({"decision": {"deny": {"reason": "not now"}}});
    let denied = ask(
        &driver,
        method::HOOK_ANSWER,
        answer("PreToolUse", &claude_call, &json!({}), deny()),
    )
    .await;
    assert!(
        denied["stdout"].as_str().unwrap().contains("deny"),
        "{denied}"
    );
    let env_file = home.join("cursor.env");
    let silent = json!({"stdout": "", "exit_code": 0});
    for (event, document, env, said) in [
        ("PreToolUse", &cursor_call, json!({}), deny()),
        ("PreToolUse", &bare_call, cursor_env.clone(), deny()),
        (
            "SessionStart",
            &cursor_start,
            json!({"CLAUDE_ENV_FILE": env_file}),
            json!({"say": "Report your lines", "lead": "claude-code:k1"}),
        ),
    ] {
        let answered = ask(
            &driver,
            method::HOOK_ANSWER,
            answer(event, document, &env, said),
        )
        .await;
        assert_eq!(answered, silent, "{event}");
    }
    assert!(!env_file.exists());
    driver.shutdown().await.unwrap();

    write(
        &home.join(".claude/settings.json"),
        json!({"enabledPlugins": {"tools@market": true}}),
    );
    let old = start(&home).await;
    let refused = old.initialize(&offer(vec![24], &home)).await;
    let Err(steery_sdk::client::CallError::NoCommonProtocol(speaks)) = refused else {
        panic!("{refused:?}");
    };
    assert_eq!(speaks.protocols, steery_sdk::PROTOCOLS);
    old.shutdown().await.unwrap();
    let plugged = start(&home).await;
    plugged
        .initialize(&offer(vec![steery_sdk::PROTOCOLS[0]], &home))
        .await
        .unwrap();
    assert_eq!(list(&plugged, json!({})).await["complete"], false);
    plugged.shutdown().await.unwrap();
    for (offered, env, road) in [
        (vec![25], json!({}), json!("maker")),
        (
            vec![25, 26],
            json!({"ANTHROPIC_BASE_URL": "https://gateway.example.com"}),
            json!("configured"),
        ),
    ] {
        write(&home.join(".claude/settings.json"), json!({ "env": env }));
        let driver = start(&home).await;
        let picked = *offered.last().unwrap();
        let initialized = driver.initialize(&offer(offered, &home)).await.unwrap();
        assert_eq!(initialized.protocol, picked);
        let models = ask(&driver, method::MODELS, json!({})).await;
        let roads: Vec<&Value> = models["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| &model["access"])
            .collect();
        assert!(!roads.is_empty() && roads.iter().all(|said| **said == road), "{models}");
        driver.shutdown().await.unwrap();
    }

    // `capacity` says whether Claude Code reaches the address of its settings, naming only
    // its scheme, host and port: never the path or the query, which can hold a key.
    let claude = home.join(".local/bin/claude");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", &claude).unwrap();
    let refused = refused_port();
    let failed = |endpoint: String| json!({"unreached": {"why": format!("connection failed at {endpoint}")}});
    for (address, reach) in [
        (
            format!("http://127.0.0.1:{refused}/v1/proxy?token=SECRET"),
            failed(format!("http://127.0.0.1:{refused}")),
        ),
        (
            format!("http://user:SECRET@127.0.0.1:{refused}"),
            failed(format!("http://127.0.0.1:{refused}")),
        ),
        (
            format!("HTTP://[::1]:{refused}"),
            failed(format!("http://[::1]:{refused}")),
        ),
        (format!("http://127.0.0.1:{}", live_port()), json!("reached")),
    ] {
        write(
            &home.join(".claude/settings.json"),
            json!({"env": {"ANTHROPIC_BASE_URL": address}}),
        );
        let driver = start_with(&home, &["PATH=/usr/bin:/bin"]).await;
        driver.initialize(&offer(vec![27], &home)).await.unwrap();
        let capacity = ask(&driver, method::CAPACITY, json!({})).await;
        let reaches: Vec<&Value> = capacity["models"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| &model["reach"])
            .collect();
        assert!(
            !reaches.is_empty() && reaches.iter().all(|said| **said == reach),
            "{capacity}"
        );
        driver.shutdown().await.unwrap();
    }

    let _ = std::fs::remove_dir_all(&home);
}
