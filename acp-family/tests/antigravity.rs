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
    let cold = spawn(vec![steery_sdk::TRACK_EXTERNAL]).await;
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

    let warm = spawn(vec![steery_sdk::TRACK_EXTERNAL]).await;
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
    // 4. An unlisted model on an unrefreshed driver triggers a live refresh fallback.
    let _ = warm
        .call(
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
        .await;
    assert!(
        sentinel.exists(),
        "unlisted model on unrefreshed driver must fall back to live model listing"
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
    let lister = spawn(vec![steery_sdk::MODEL_ACCESS]).await;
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
        [
            ("gemini-4-neon", "maker"),
            ("claude-opus-5-5", "third_party")
        ]
    );

    let _ = std::fs::remove_dir_all(&dir);
}
