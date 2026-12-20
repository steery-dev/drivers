//! The driver, run as the runtime runs it, with two copies of Claude Code here: `setup/plan`
//! names the newest copy, whichever comes first on `PATH`, and an update of the other copy
//! moves the driver to that copy while the driver runs. On Alis-Mac-mini (2026-12-19) Steery
//! kept running a `claude` 2.1.220 first on `PATH` after `claude update` brought
//! `~/.local/bin/claude` to a newer release.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::Client;
use steery_sdk::{method, wire};

/// A stand-in `claude` at `path` that says `release` for `--version`, written whole and then
/// moved in place, as an update replaces the file.
fn claude(path: &Path, release: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let written = path.with_extension("new");
    std::fs::write(&written, format!("#!/bin/sh\necho '{release} (Claude Code)'\n")).unwrap();
    std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&written, path).unwrap();
}

async fn plan(driver: &Client) -> Value {
    driver
        .call(
            method::SETUP_PLAN,
            json!({"mcp_url": "http://127.0.0.1:7/mcp", "skill": "# Steery",
                   "hook": "steery hook claude-code", "door": "ws://127.0.0.1:7/door",
                   "release": "7.0.0", "timeout": 600}),
            Duration::from_secs(30),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn setup_plan_names_the_newest_copy_of_claude() {
    let home = std::env::temp_dir().join(format!("steery-claude-newest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let brew = home.join("brew/bin/claude");
    let installed = home.join(".local/bin/claude");
    claude(&brew, "2.1.220");
    claude(&installed, "2.1.300");
    let argv = vec![
        "-i".to_owned(),
        format!("HOME={}", home.display()),
        format!("PATH={}:/usr/bin:/bin", brew.parent().unwrap().display()),
        env!("CARGO_BIN_EXE_steery-driver-claude-code").to_owned(),
    ];
    let driver = Client::spawn(Path::new("/usr/bin/env"), &argv, None)
        .await
        .unwrap();
    driver
        .initialize(&wire::InitializeParams {
            protocol: vec![27],
            runtime: wire::Runtime {
                release: "7.0.0".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.clone(),
            config: home.join(".config/steery"),
            settings: Default::default(),
            methods: None,
        })
        .await
        .unwrap();

    // The copy in the installer's folder is newer than the one first on `PATH`.
    let planned = plan(&driver).await;
    assert_eq!(planned["found"]["binary"], json!(installed), "{planned}");
    assert_eq!(planned["found"]["release"], "2.1.300", "{planned}");
    let ran_not = format!("Steery does not run {}", brew.display());
    assert!(
        planned["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note.as_str().unwrap_or_default().contains(&ran_not)),
        "{planned}"
    );

    // An update of the copy first on `PATH` makes that copy the newest, with no restart.
    claude(&brew, "2.1.400");
    let planned = plan(&driver).await;
    assert_eq!(planned["found"]["binary"], json!(brew), "{planned}");
    assert_eq!(planned["found"]["release"], "2.1.400", "{planned}");

    driver.shutdown().await.unwrap();

    // A probe with no bundle credentials must never ask the host login.
    let overlay = home.join("empty-account");
    std::fs::create_dir(&overlay).unwrap();
    let called = home.join("host-auth");
    for binary in [&installed, &brew] {
        std::fs::write(binary, format!("#!/bin/sh\ntouch '{}'\n", called.display())).unwrap();
    }
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_steery-driver-claude-code"))
        .env_clear()
        .env("HOME", &home)
        .env("PATH", format!("{}:/usr/bin:/bin", brew.parent().unwrap().display()))
        .env("CLAUDE_CONFIG_DIR", &overlay)
        .arg("bundle-probe")
        .output()
        .unwrap();
    assert!(run.status.success());
    assert!(!called.exists());
    let probe: Value = serde_json::from_slice(&run.stdout).unwrap();
    assert!(probe["account"].is_null());
    let _ = std::fs::remove_dir_all(&home);
}
