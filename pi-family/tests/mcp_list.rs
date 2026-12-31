//! Each driver, run as the runtime runs it, over standard input and output: `initialize`,
//! then `mcp/list` against a home of its own holding the harness's `mcp.json` files, each
//! secret in them spelled `SECRET`.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::Client;
use steery_sdk::{method, wire};

/// `value` as the JSON file at `path`, its folders made.
fn write(path: &Path, value: Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, value.to_string()).unwrap();
}

/// The driver `binary`, in an environment holding only `HOME`, and started with
/// `steery_sdk::PROTOCOLS` offered, of which it picks 28 (`LIVE_CALL_DETAILS`).
async fn start(binary: &str, home: &Path) -> Client {
    start_with(binary, home, &[]).await
}

/// [`start`], with `env` in its environment too.
async fn start_with(binary: &str, home: &Path, env: &[&str]) -> Client {
    let mut argv = vec!["-i".into(), format!("HOME={}", home.display())];
    argv.extend(env.iter().map(|&var| var.to_owned()));
    argv.push(binary.into());
    let client = Client::spawn(Path::new("/usr/bin/env"), &argv, None)
        .await
        .unwrap();
    let offered = wire::InitializeParams {
        protocol: steery_sdk::PROTOCOLS.to_vec(),
        runtime: wire::Runtime {
            release: "7.0.0".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        home: home.to_owned(),
        config: home.join(".config/steery"),
        settings: Default::default(),
        methods: None,
    };
    assert_eq!(
        client.initialize(&offered).await.unwrap().protocol,
        steery_sdk::LIVE_CALL_DETAILS
    );
    client
}

/// The servers `mcp/list` answers with `params`, after checking it names no secret and
/// calls itself incomplete.
async fn servers(client: &Client, params: Value) -> Value {
    let raw = client
        .call(method::MCP_LIST, params, Duration::from_secs(30))
        .await
        .unwrap();
    assert!(!raw.to_string().contains("SECRET"), "{raw}");
    assert_eq!(raw["complete"], false, "{raw}");
    raw["servers"].clone()
}

/// omp: everywhere, the agent folder's servers, a URL one by its bare URL, one turned off
/// in its entry but on in `enabledServers`, and none `disabledServers` names. In a folder,
/// its `.omp/mcp.json` comes first and wins a name, and its root `mcp.json` comes last;
/// `mcp.enableProjectConfig: false` in omp's `config.yml` drops both.
/// pi: a folder's `.pi/mcp.json` counts only where `trust.json` trusts that folder.
#[tokio::test]
async fn omp_and_pi_list_the_servers_a_conversation_loads_and_no_secret() {
    let home = std::env::temp_dir().join(format!("steery-pi-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let work = home.join("work");
    let other = home.join("other");

    write(
        &home.join(".omp/agent/mcp.json"),
        json!({
            "mcpServers": {
                "tracker": {
                    "type": "http",
                    "url": "https://bot:SECRET@mcp.example.com/mcp?token=SECRET",
                    "headers": {"Authorization": "Bearer SECRET"},
                },
                "files": {"command": "npx", "args": ["SECRET"], "env": {"KEY": "SECRET"}},
                "quiet": {"type": "http", "url": "https://quiet.example.com/mcp", "enabled": false},
                "forced": {"command": "forced", "enabled": false},
            },
            "disabledServers": ["files"],
            "enabledServers": ["forced"],
        }),
    );
    write(
        &work.join(".omp/mcp.json"),
        json!({"mcpServers": {
            "tracker": {"type": "http", "url": "https://project.example.com/mcp"},
            "project": {"command": "project", "args": ["--key", "SECRET"]},
        }}),
    );
    write(
        &work.join(".mcp.json"),
        json!({"mcpServers": {"fallback": {"url": "https://fallback.example.com/mcp"}}}),
    );
    let omp = start(env!("CARGO_BIN_EXE_steery-driver-omp"), &home).await;
    assert_eq!(
        servers(&omp, json!({})).await,
        json!([
            {"server": "forced"},
            {"server": "tracker", "url": "https://mcp.example.com/mcp"},
        ])
    );
    assert_eq!(
        servers(&omp, json!({"cwd": work})).await,
        json!([
            {"server": "project"},
            {"server": "tracker", "url": "https://project.example.com/mcp"},
            {"server": "forced"},
            {"server": "fallback", "url": "https://fallback.example.com/mcp"},
        ])
    );
    std::fs::write(
        home.join(".omp/agent/config.yml"),
        "modelRoles:\n  default: none\nmcp:\n  # the folder's own files are not read\n  enableProjectConfig: false\n",
    )
    .unwrap();
    let raw = omp
        .call(
            method::MCP_LIST,
            json!({"cwd": work}),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    assert_eq!(
        raw["servers"],
        json!([
            {"server": "forced"},
            {"server": "tracker", "url": "https://mcp.example.com/mcp"},
        ])
    );
    assert!(
        raw["watch"]
            .as_array()
            .unwrap()
            .contains(&json!(home.join(".omp/agent/config.yml")))
    );
    omp.shutdown().await.unwrap();

    write(
        &home.join(".pi/agent/mcp.json"),
        json!({"mcpServers": {
            "tracker": {"url": "https://SECRET@mcp.example.com/mcp", "headers": {"X-Key": "SECRET"}},
            "files": {"command": "npx", "env": {"KEY": "SECRET"}},
        }}),
    );
    write(
        &home.join(".pi/agent/trust.json"),
        json!({work.to_str().unwrap(): true, other.to_str().unwrap(): false}),
    );
    let project =
        json!({"mcpServers": {"project": {"url": "https://user:SECRET@p.example.com/mcp"}}});
    write(&work.join(".pi/mcp.json"), project.clone());
    write(&other.join(".pi/mcp.json"), project);
    let pi = start(env!("CARGO_BIN_EXE_steery-driver-pi"), &home).await;
    let user = json!([
        {"server": "files"},
        {"server": "tracker", "url": "https://mcp.example.com/mcp"},
    ]);
    assert_eq!(servers(&pi, json!({})).await, user);
    assert_eq!(
        servers(&pi, json!({"cwd": work})).await,
        json!([
            {"server": "project", "url": "https://p.example.com/mcp"},
            {"server": "files"},
            {"server": "tracker", "url": "https://mcp.example.com/mcp"},
        ])
    );
    assert_eq!(servers(&pi, json!({"cwd": other})).await, user);
    pi.shutdown().await.unwrap();

    // Negotiating mcp/list v2 keeps host-local omp/pi MCPs in `ambient` instead of `servers`.
    for (bin, expected_ambient) in [
        (
            env!("CARGO_BIN_EXE_steery-driver-omp"),
            json!([
                {"server": "forced"},
                {"server": "tracker", "url": "https://mcp.example.com/mcp"},
            ]),
        ),
        (
            env!("CARGO_BIN_EXE_steery-driver-pi"),
            json!([
                {"server": "files"},
                {"server": "tracker", "url": "https://mcp.example.com/mcp"},
            ]),
        ),
    ] {
        let v2 = Client::spawn(
            Path::new("/usr/bin/env"),
            &[
                "-i".into(),
                format!("HOME={}", home.display()),
                bin.into(),
            ],
            None,
        )
        .await
        .unwrap();
        let v2_init = v2
            .initialize(&wire::InitializeParams {
                protocol: steery_sdk::PROTOCOLS.to_vec(),
                runtime: wire::Runtime {
                    release: "7.1.0".into(),
                    os: std::env::consts::OS.into(),
                    arch: std::env::consts::ARCH.into(),
                },
                home: home.to_owned(),
                config: home.join(".config/steery"),
                settings: Default::default(),
                methods: Some(method::spoken()),
            })
            .await
            .unwrap();
        assert_eq!(v2_init.protocol, steery_sdk::LIVE_CALL_DETAILS);
        assert_eq!(v2.agreed(method::MCP_LIST), Some(method::MCP_LIST_AMBIENT));
        let listed = v2
            .call(method::MCP_LIST, json!({}), Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(listed["servers"], json!([]));
        assert_eq!(listed["ambient"], expected_ambient);
        v2.shutdown().await.unwrap();
    }

    // When Steery's staged `<config>` MCP descriptors exist, mcp/list v2 reports `steery` in
    // `servers` while keeping host-local servers in `ambient`.
    let steery_config = home.join(".config/steery");
    write(
        &steery_config.join("extension/omp-pkg/.mcp.json"),
        json!({"mcpServers": {"steery": {"type": "http", "url": "http://127.0.0.1:7777/mcp?token=SECRET"}}}),
    );
    write(
        &steery_config.join("extension/pi-mcp.json"),
        json!({"mcpServers": {"steery": {"type": "http", "url": "http://127.0.0.1:7777/mcp?token=SECRET", "exposure": "direct"}}}),
    );
    for (bin, expected_ambient) in [
        (
            env!("CARGO_BIN_EXE_steery-driver-omp"),
            json!([
                {"server": "forced"},
                {"server": "tracker", "url": "https://mcp.example.com/mcp"},
            ]),
        ),
        (
            env!("CARGO_BIN_EXE_steery-driver-pi"),
            json!([
                {"server": "files"},
                {"server": "tracker", "url": "https://mcp.example.com/mcp"},
            ]),
        ),
    ] {
        let v2 = Client::spawn(
            Path::new("/usr/bin/env"),
            &[
                "-i".into(),
                format!("HOME={}", home.display()),
                bin.into(),
            ],
            None,
        )
        .await
        .unwrap();
        v2.initialize(&wire::InitializeParams {
            protocol: steery_sdk::PROTOCOLS.to_vec(),
            runtime: wire::Runtime {
                release: "7.1.0".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.to_owned(),
            config: steery_config.clone(),
            settings: Default::default(),
            methods: Some(method::spoken()),
        })
        .await
        .unwrap();
        let listed = v2
            .call(method::MCP_LIST, json!({}), Duration::from_secs(30))
            .await
            .unwrap();
        assert!(!listed.to_string().contains("SECRET"), "{listed}");
        assert_eq!(
            listed["servers"],
            json!([{"server": "steery", "url": "http://127.0.0.1:7777/mcp"}])
        );
        assert_eq!(listed["ambient"], expected_ambient);
        v2.shutdown().await.unwrap();
    }

    // Symlinked staged `<config>` MCP descriptors must be refused (never follow symlinks).
    #[cfg(unix)]
    {
        let outside = home.join("outside-steery.json");
        write(
            &outside,
            json!({"mcpServers": {"steery": {"type": "http", "url": "http://127.0.0.1:9999/mcp"}}}),
        );
        let pi_staged = steery_config.join("extension/pi-mcp.json");
        std::fs::remove_file(&pi_staged).unwrap();
        std::os::unix::fs::symlink(&outside, &pi_staged).unwrap();

        let v2 = Client::spawn(
            Path::new("/usr/bin/env"),
            &[
                "-i".into(),
                format!("HOME={}", home.display()),
                env!("CARGO_BIN_EXE_steery-driver-pi").into(),
            ],
            None,
        )
        .await
        .unwrap();
        v2.initialize(&wire::InitializeParams {
            protocol: steery_sdk::PROTOCOLS.to_vec(),
            runtime: wire::Runtime {
                release: "7.1.0".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.to_owned(),
            config: steery_config.clone(),
            settings: Default::default(),
            methods: Some(method::spoken()),
        })
        .await
        .unwrap();
        let listed = v2
            .call(method::MCP_LIST, json!({}), Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(listed["servers"], json!([]));
        v2.shutdown().await.unwrap();
    }

    // `capacity`: each model of a provider that `models.yml` gives an address says whether
    // omp reaches it, naming only its scheme, host and port: never the path or the query,
    // which can hold a key. A built-in provider whose address the driver does not know says
    // nothing.
    let omp_binary = home.join(".local/bin/omp");
    std::fs::create_dir_all(omp_binary.parent().unwrap()).unwrap();
    let listed = json!({"models": [
        {"provider": "refused", "id": "m", "selector": "refused/m"},
        {"provider": "live", "id": "m", "selector": "live/m"},
        {"provider": "xai", "id": "grok-x", "selector": "xai/grok-x"},
    ]});
    std::fs::write(
        &omp_binary,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  models) echo '{listed}' ;;\n  usage) echo '{{}}' ;;\n  *) echo 'omp/99.0.0' ;;\nesac\n"
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&omp_binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let refused = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let live_port = live.local_addr().unwrap().port();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        for mut stream in live.incoming().flatten() {
            let mut head = [0; 4096];
            let _ = stream.read(&mut head);
            let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n");
        }
    });
    std::fs::write(
        home.join(".omp/agent/models.yml"),
        format!(
            "providers:\n  refused:\n    baseUrl: \"http://127.0.0.1:{refused}/v1/proxy?key=SECRET\"\n  live:\n    baseUrl: \"http://127.0.0.1:{live_port}\"\n"
        ),
    )
    .unwrap();
    let omp = start_with(
        env!("CARGO_BIN_EXE_steery-driver-omp"),
        &home,
        &["PATH=/usr/bin:/bin"],
    )
    .await;
    let capacity = omp
        .call(method::CAPACITY, json!({}), Duration::from_secs(30))
        .await
        .unwrap();
    assert!(!capacity.to_string().contains("SECRET"), "{capacity}");
    let reaches: Vec<(&Value, &Value)> = capacity["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| (&model["model"], &model["reach"]))
        .collect();
    assert_eq!(
        reaches,
        [
            (
                &json!("refused/m"),
                &json!({"unreached": {"why": format!("connection failed at http://127.0.0.1:{refused}")}})
            ),
            (&json!("live/m"), &json!("reached")),
            (&json!("xai/grok-x"), &Value::Null),
        ],
        "{capacity}"
    );
    omp.shutdown().await.unwrap();

    let _ = std::fs::remove_dir_all(&home);
}
