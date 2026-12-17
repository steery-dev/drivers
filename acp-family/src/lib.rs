//! Steery's drivers for the harnesses that speak the Agent Client Protocol (ACP).
//!
//! One library, one binary per harness. [`Harness`] names each one; each harness's driver
//! lives in its own module and answers the program protocol for it alone. What two of them
//! share, such as reading ACP's `session/update` records, is a module of its own.

mod antigravity;
mod gemini;
mod harness;
mod jsonc;
mod listing;
mod turn;

pub use harness::Harness;

/// Declarative AI bundle mount preset emitted by `<driver> bundle-spec`.
pub fn bundle_spec(harness: Harness) -> serde_json::Value {
    match harness {
        Harness::Gemini => serde_json::json!({
            "description": "Isolated Gemini CLI account overlay via projected HOME shielding ~/.gemini.",
            "recommended_tier": "member",
            "recommended_lease_mode": "exclusive",
            "mount": {
                "project_home": true,
                "home_overlays": [".gemini"],
                "shield_home_paths": [".gemini"],
                "exclude_globs": [
                    "antigravity-cli/",
                    "tmp/",
                    "logs/",
                    "*.jsonl",
                    "*.log",
                    "*.sqlite",
                    "*.sqlite-wal",
                    "*.sqlite-shm",
                    "*.db",
                    "*.db-wal",
                    "*.db-shm"
                ],
                "scrub_env": ["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                "login_command": ["gemini"]
            }
        }),
        Harness::Antigravity => serde_json::json!({
            "description": "Isolated Antigravity CLI account overlay via projected HOME with portable file token storage.",
            "recommended_tier": "member",
            "recommended_lease_mode": "exclusive",
            "mount": {
                "project_home": true,
                "home_overlays": [".gemini/antigravity-cli"],
                "shield_home_paths": [
                    ".gemini/antigravity-cli",
                    ".gemini/antigravity-unified-session"
                ],
                "exclude_globs": [
                    "annotations/",
                    "bin/",
                    "brain/",
                    "builtin/",
                    "cache/",
                    "conversations/",
                    "crashes/",
                    "daemon/",
                    "implicit/",
                    "log/",
                    "logs/",
                    "mcp/",
                    "persistent_terminals/",
                    "plugin_cli_shims/",
                    "presence/",
                    "steery/",
                    "updater/",
                    "*.db",
                    "*.db-wal",
                    "*.db-shm",
                    "*.pb",
                    "*.pbtxt",
                    "*.sqlite",
                    "*.sqlite-wal",
                    "*.sqlite-shm",
                    "*.jsonl",
                    "*.log",
                    "*.tmp",
                    "last_check.timestamp"
                ],
                "static_env": {
                    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE": "1"
                },
                "scrub_env": [
                    "GEMINI_API_KEY",
                    "GOOGLE_API_KEY",
                    "ANTIGRAVITY_AGENT",
                    "ANTIGRAVITY_AGENTAPI_EXE",
                    "ANTIGRAVITY_APP_DATA_DIR",
                    "ANTIGRAVITY_CONVERSATION_ID",
                    "ANTIGRAVITY_CSRF_TOKEN",
                    "ANTIGRAVITY_LS_ADDRESS",
                    "ANTIGRAVITY_LS_VERSION",
                    "ANTIGRAVITY_PROJECT_ID",
                    "ANTIGRAVITY_ROOT_CONVERSATION_ID",
                    "ANTIGRAVITY_SOURCE_METADATA",
                    "ANTIGRAVITY_TRAJECTORY_ID"
                ],
                "login_command": ["agy", "login"]
            }
        }),
    }
}

/// Serve the driver for `harness` on standard input and output. Each binary is also the
/// turn mode that its `start` plans (`<binary> turn ...`) and emits its declarative AI bundle
/// mount preset via `<binary> bundle-spec`.
pub async fn serve(harness: Harness) -> std::io::Result<()> {
    match harness {
        Harness::Gemini => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(gemini::drive::Turns::new(), std::env::args().skip(2)).await,
            Some("bundle-spec") => {
                println!("{}", bundle_spec(Harness::Gemini));
                Ok(())
            }
            _ => steery_sdk::serve(|_notifier| gemini::Driver::default()).await,
        },
        Harness::Antigravity => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(antigravity::drive::Turns, std::env::args().skip(2)).await,
            Some("bundle-spec") => {
                println!("{}", bundle_spec(Harness::Antigravity));
                Ok(())
            }
            _ => steery_sdk::serve(antigravity::Driver::new).await,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::{Harness, bundle_spec};

    #[test]
    fn antigravity_bundle_spec_forces_portable_file_tokens_and_shields_host_session() {
        let spec = bundle_spec(Harness::Antigravity);
        let mount = &spec["mount"];

        assert_eq!(mount["static_env"]["AGY_CLI_FORCE_FILE_TOKEN_STORAGE"], "1");
        assert_eq!(mount["login_command"], serde_json::json!(["agy", "login"]));
        assert!(
            mount.get("include_paths").is_none(),
            "antigravity preset must stay immune to CLI token filename drift"
        );

        let shields: Vec<&str> = mount["shield_home_paths"]
            .as_array()
            .expect("shield_home_paths array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(shields.contains(&".gemini/antigravity-cli"));
        assert!(shields.contains(&".gemini/antigravity-unified-session"));

        let excludes: Vec<&str> = mount["exclude_globs"]
            .as_array()
            .expect("exclude_globs array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(excludes.contains(&"*.pbtxt"));
        assert!(
            excludes.iter().all(|g| !g.contains("**")),
            "exclude_globs should stick to dir/ and suffix globs"
        );

        let scrubbed: Vec<&str> = mount["scrub_env"]
            .as_array()
            .expect("scrub_env array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for var in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_AGENTAPI_EXE",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_LS_ADDRESS",
            "ANTIGRAVITY_LS_VERSION",
            "ANTIGRAVITY_PROJECT_ID",
            "ANTIGRAVITY_ROOT_CONVERSATION_ID",
            "ANTIGRAVITY_SOURCE_METADATA",
            "ANTIGRAVITY_TRAJECTORY_ID",
        ] {
            assert!(scrubbed.contains(&var), "missing scrubbed env var {var}");
        }
    }
}
