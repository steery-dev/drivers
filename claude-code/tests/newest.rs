//! The driver, run as the runtime runs it, with two copies of Claude Code here: `setup/plan`
//! names the newest copy, whichever comes first on `PATH`, an update of the other copy moves
//! the driver to that copy while the driver runs, ties go to the first copy on `PATH`, a
//! transient `--version` probe failure recovers in the same driver process with unchanged file
//! identity, and a persistently hanging copy is bounded and killed without stalling rapid calls.
//! On Alis-Mac-mini (2026-12-19) Steery kept running a `claude` 2.1.220 first on `PATH` after
//! `claude update` brought `~/.local/bin/claude` to a newer release.

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};
use steery_driver_common::program::{PROBE, PROBE_RETRY};
use steery_sdk::client::Client;
use steery_sdk::{method, wire};

/// Write an executable script whole and rename it into place, as an update replaces the file.
fn write_script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let written = path.with_extension("new");
    std::fs::write(&written, body).unwrap();
    std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::rename(&written, path).unwrap();
}

/// A stand-in `claude` at `path` that says `release` for `--version`, written whole and then
/// moved in place, as an update replaces the file.
fn claude(path: &Path, release: &str) {
    write_script(path, &format!("#!/bin/sh\necho '{release} (Claude Code)'\n"));
}

fn identity(path: &Path) -> (u64, u64, u64, SystemTime) {
    let meta = std::fs::metadata(path).unwrap();
    (meta.dev(), meta.ino(), meta.len(), meta.modified().unwrap())
}

async fn spawn_driver(home: &Path, path_dir: &Path) -> Client {
    let argv = vec![
        "-i".to_owned(),
        format!("HOME={}", home.display()),
        format!("PATH={}:/usr/bin:/bin", path_dir.display()),
        env!("CARGO_BIN_EXE_steery-driver-claude-code").to_owned(),
    ];
    let driver = Client::spawn(Path::new("/usr/bin/env"), &argv, None)
        .await
        .unwrap();
    let initialized = driver
        .initialize(&wire::InitializeParams {
            protocol: steery_sdk::PROTOCOLS.to_vec(),
            runtime: wire::Runtime {
                release: "7.0.0".into(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
            },
            home: home.to_path_buf(),
            config: home.join(".config/steery"),
            settings: Default::default(),
            methods: None,
        })
        .await
        .unwrap();
    assert_eq!(initialized.protocol, steery_sdk::LIVE_CALL_DETAILS);
    driver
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
    let driver = spawn_driver(&home, brew.parent().unwrap()).await;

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

    // When both copies report the same release, the tie goes to the copy first on `PATH`.
    claude(&installed, "2.1.400");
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

#[tokio::test]
async fn transient_probe_failure_recovers_with_unchanged_file_identity() {
    let home =
        std::env::temp_dir().join(format!("steery-claude-fail-once-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let brew = home.join("brew/bin/claude");
    let installed = home.join(".local/bin/claude");
    let state = home.join("probe-state");
    std::fs::create_dir_all(&state).unwrap();
    let failed_once = state.join("failed-once");
    let probe_log = state.join("probes.log");

    claude(&brew, "2.1.220");
    write_script(
        &installed,
        &format!(
            "#!/bin/sh\necho probe >> '{}'\nif [ ! -f '{}' ]; then\n  : > '{}'\n  exit 1\nfi\necho '2.1.300 (Claude Code)'\n",
            probe_log.display(),
            failed_once.display(),
            failed_once.display(),
        ),
    );
    let before = identity(&installed);
    let driver = spawn_driver(&home, brew.parent().unwrap()).await;

    // First setup/plan hits the transient failure on `installed` and falls back to `brew`.
    let planned = plan(&driver).await;
    assert_eq!(planned["found"]["binary"], json!(brew), "{planned}");
    assert_eq!(planned["found"]["release"], "2.1.220", "{planned}");
    assert_eq!(
        std::fs::read_to_string(&probe_log).unwrap().lines().count(),
        1,
        "installed probed once on initial failure"
    );

    // An immediate second call within the retry window does not hammer `installed`.
    let planned = plan(&driver).await;
    assert_eq!(planned["found"]["binary"], json!(brew), "{planned}");
    assert_eq!(
        std::fs::read_to_string(&probe_log).unwrap().lines().count(),
        1,
        "negative cache suppressed immediate re-probe"
    );

    // After the bounded retry delay expires, the same driver process re-probes `installed`
    // without any file change and picks 2.1.300 across 20 consecutive setup plans.
    tokio::time::sleep(PROBE_RETRY + Duration::from_millis(250)).await;
    for i in 0..20 {
        let planned = plan(&driver).await;
        assert_eq!(
            planned["found"]["binary"],
            json!(installed),
            "plan {i}: {planned}"
        );
        assert_eq!(
            planned["found"]["release"], "2.1.300",
            "plan {i}: {planned}"
        );
    }
    assert_eq!(
        identity(&installed),
        before,
        "file identity stayed unchanged across recovery"
    );

    driver.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn persistent_timeout_is_bounded_killed_and_negatively_cached() {
    let home = std::env::temp_dir().join(format!("steery-claude-timeout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let brew = home.join("brew/bin/claude");
    let installed = home.join(".local/bin/claude");
    let state = home.join("timeout-state");
    std::fs::create_dir_all(&state).unwrap();
    let pid_file = state.join("pid");
    let hang_log = state.join("hangs.log");

    claude(&brew, "2.1.220");
    write_script(
        &installed,
        &format!(
            "#!/bin/sh\necho hang >> '{}'\necho $$ > '{}'\nexec sleep 60\n",
            hang_log.display(),
            pid_file.display(),
        ),
    );
    let driver = spawn_driver(&home, brew.parent().unwrap()).await;

    // First setup/plan waits up to PROBE, kills the hanging probe, and falls back to `brew`.
    let started = Instant::now();
    let planned = plan(&driver).await;
    let first_elapsed = started.elapsed();
    assert_eq!(planned["found"]["binary"], json!(brew), "{planned}");
    assert_eq!(planned["found"]["release"], "2.1.220", "{planned}");
    assert!(
        first_elapsed >= PROBE && first_elapsed < PROBE + Duration::from_secs(3),
        "first timeout elapsed {first_elapsed:?}"
    );

    // An immediate follow-up reuses the bounded negative cache without stalling another PROBE.
    let second_started = Instant::now();
    let planned = plan(&driver).await;
    let second_elapsed = second_started.elapsed();
    assert_eq!(planned["found"]["binary"], json!(brew), "{planned}");
    assert_eq!(planned["found"]["release"], "2.1.220", "{planned}");
    assert!(
        second_elapsed < Duration::from_secs(1),
        "cached failure stalled for {second_elapsed:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&hang_log).unwrap().lines().count(),
        1,
        "hanging copy was probed only once within retry delay"
    );

    // Verify the timed-out probe child was killed.
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let alive = || {
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .is_ok_and(|ps| {
                let stat = String::from_utf8_lossy(&ps.stdout);
                !stat.trim().is_empty() && !stat.trim().starts_with('Z')
            })
    };
    for _ in 0..50 {
        if !alive() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive(), "timed-out probe pid {} was killed", pid.trim());

    driver.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&home);
}
