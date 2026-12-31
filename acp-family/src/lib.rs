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
    use steery_driver_common::isolation::{
        GOOGLE_SCRUB_ENV, exclude_globs, scrub_env, shield_home_paths,
    };

    match harness {
        Harness::Gemini => serde_json::json!({
            "description": "Isolated Gemini CLI account overlay via projected HOME shielding ~/.gemini.",
            "recommended_tier": "member",
            "recommended_lease_mode": "exclusive",
            "workspace_state": true,
            "history_dirs": ["home/.gemini/tmp", "home/.gemini/steery"],
            "mount": {
                "project_home": true,
                "home_overlays": [".gemini"],
                "shield_home_paths": shield_home_paths(&[".gemini"]),
                "session_state_globs": [
                    "tmp/",
                    "steery/"
                ],
                "exclude_globs": exclude_globs(&[
                    "antigravity-cli/",
                    "commands/",
                    "hooks/",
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
                ]),
                "scrub_env": scrub_env(
                    GOOGLE_SCRUB_ENV,
                    &[
                        "GEMINI_CLI_HOME",
                        "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
                        "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
                        "GEMINI_SYSTEM_MD",
                    ],
                ),
                "login_command": ["gemini"]
            }
        }),
        Harness::Antigravity => serde_json::json!({
            "provider_setup_url": "https://antigravity.google/docs/getting-started",
            "description": "Isolated Antigravity CLI account overlay via projected HOME with portable file token storage.",
            "recommended_tier": "member",
            "recommended_lease_mode": "exclusive",
            "workspace_state": true,
            "history_dirs": [
                "home/.gemini/antigravity-cli/brain",
                "home/.gemini/antigravity-cli/conversations",
                "home/.gemini/antigravity-cli/steery"
            ],
            "mount": {
                "project_home": true,
                "home_overlays": [".gemini/antigravity-cli"],
                "shield_home_paths": shield_home_paths(&[
                    ".gemini/antigravity-cli",
                    ".gemini/antigravity-unified-session",
                    ".gemini/config"
                ]),
                "session_state_globs": [
                    "brain/",
                    "conversations/",
                    "presence/",
                    "steery/",
                    "history.jsonl",
                    "conversation_summaries.db",
                    "conversation_summaries.db-wal",
                    "conversation_summaries.db-shm"
                ],
                "exclude_globs": exclude_globs(&[
                    "annotations/",
                    "bin/",
                    "brain/",
                    "builtin/",
                    "cache/",
                    "conversations/",
                    "crashes/",
                    "daemon/",
                    "implicit/",
                    "installation_id",
                    "log/",
                    "logs/",
                    "mcp/",
                    "media_cas/",
                    "persistent_terminals/",
                    "plugin_cli_shims/",
                    "plugins/",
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
                ]),
                "static_env": {
                    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE": "1"
                },
                "scrub_env": scrub_env(
                    GOOGLE_SCRUB_ENV,
                    &[
                        "ANTIGRAVITY_AGENT",
                        "ANTIGRAVITY_AGENTAPI_EXE",
                        "ANTIGRAVITY_APP_DATA_DIR",
                        "ANTIGRAVITY_CONVERSATION_ID",
                        "ANTIGRAVITY_CSRF_TOKEN",
                        "ANTIGRAVITY_SERVER_CSRF_TOKEN",
                        "ANTIGRAVITY_LS_ADDRESS",
                        "ANTIGRAVITY_LS_VERSION",
                        "ANTIGRAVITY_PROJECT_ID",
                        "ANTIGRAVITY_ROOT_CONVERSATION_ID",
                        "ANTIGRAVITY_SOURCE_METADATA",
                        "ANTIGRAVITY_TRAJECTORY_ID",
                        "AGY_ADC_AUTH",
                    ],
                ),
                "login_command": ["agy", "login"]
            }
        }),
    }
}

/// Probe safe account and plan display metadata (`<driver> bundle-probe`) inside an isolated
/// bundle overlay. Never returns credentials or tokens.
async fn bundle_probe(harness: Harness) -> steery_driver_common::bundle_probe::BundleProbe {
    use steery_driver_common::bundle_probe::{
        BundleProbe, PROBE_WITHIN, parse_antigravity_login_status, parse_gemini_accounts,
    };
    use steery_driver_common::program::{ask_within, helper};

    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return BundleProbe::default();
    };
    match harness {
        Harness::Gemini => {
            let path = home.join(".gemini").join("google_accounts.json");
            match std::fs::read_to_string(path) {
                Ok(text) => parse_gemini_accounts(&text),
                Err(_) => BundleProbe::default(),
            }
        }
        Harness::Antigravity => {
            let Some(binary) = antigravity::binary(&home) else {
                return BundleProbe::default();
            };
            let Ok(probe_home) = antigravity::ProbeHome::new(&home) else {
                return BundleProbe::default();
            };
            let mut command = helper(&binary);
            command
                .args(["login", "--status"])
                .env("HOME", probe_home.home())
                .current_dir(probe_home.cwd());
            let (login, usage) = tokio::join!(
                ask_within(command, PROBE_WITHIN),
                tokio::time::timeout(PROBE_WITHIN, antigravity::quota::read(&home, &[])),
            );
            let mut probe = match login {
                Ok(answer) if answer.code == Some(0) => {
                    parse_antigravity_login_status(&String::from_utf8_lossy(&answer.stdout))
                }
                _ => BundleProbe::default(),
            };
            if let Ok(Ok(quota)) = usage {
                for group in quota.groups {
                    probe.add_quota_group(group);
                }
            }
            probe
        }
    }
}

/// Serve the driver for `harness` on standard input and output. Each binary is also the
/// turn mode that its `start` plans (`<binary> turn ...`), emits its declarative AI bundle
/// mount preset via `<binary> bundle-spec`, and probes safe display metadata via
/// `<binary> bundle-probe`.
pub async fn serve(harness: Harness) -> std::io::Result<()> {
    match harness {
        Harness::Gemini => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(gemini::drive::Turns::new(), std::env::args().skip(2)).await,
            Some("bundle-spec") => {
                println!("{}", bundle_spec(Harness::Gemini));
                Ok(())
            }
            Some("bundle-probe") => {
                println!("{}", bundle_probe(Harness::Gemini).await.to_json());
                Ok(())
            }
            _ => steery_sdk::serve(|_notifier| gemini::Driver::default()).await,
        },
        Harness::Antigravity => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(antigravity::drive::Turns, std::env::args().skip(2)).await,
            Some("hook-signal") => {
                turn::hook_signal(std::env::args().skip(2));
                Ok(())
            }
            Some("bundle-spec") => {
                println!("{}", bundle_spec(Harness::Antigravity));
                Ok(())
            }
            Some("bundle-probe") => {
                println!("{}", bundle_probe(Harness::Antigravity).await.to_json());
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
        assert!(shields.contains(&".gemini/config"));
        assert!(shields.contains(&".agents"));

        let excludes: Vec<&str> = mount["exclude_globs"]
            .as_array()
            .expect("exclude_globs array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(excludes.contains(&"*.pbtxt"));
        assert!(excludes.contains(&"media_cas/"));
        assert!(excludes.contains(&"installation_id"));
        assert!(excludes.contains(&"skills/"));
        assert!(excludes.contains(&"AGENTS.md"));
        assert!(excludes.contains(&"mcp.json"));
        assert!(
            excludes.iter().all(|g| !g.contains("**")),
            "exclude_globs should stick to dir/ and suffix globs"
        );

        assert_eq!(spec["workspace_state"].as_bool(), Some(true));
        let agy_state: Vec<&str> = mount["session_state_globs"]
            .as_array()
            .expect("session_state_globs array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(agy_state.contains(&"brain/"));
        assert!(agy_state.contains(&"conversations/"));
        assert!(agy_state.contains(&"steery/"));
        for ambient in ["skills/", "AGENTS.md", "mcp.json", "settings.json"] {
            assert!(!agy_state.contains(&ambient));
        }

        let gemini_spec = bundle_spec(Harness::Gemini);
        assert_eq!(gemini_spec["workspace_state"].as_bool(), Some(true));
        let gemini_state: Vec<&str> = gemini_spec["mount"]["session_state_globs"]
            .as_array()
            .expect("gemini session_state_globs array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(gemini_state.contains(&"tmp/"));
        assert!(gemini_state.contains(&"steery/"));
        for ambient in ["skills/", "hooks/", "GEMINI.md", "mcp.json", "settings.json"] {
            assert!(!gemini_state.contains(&ambient));
        }
        let gemini_shields: Vec<&str> = gemini_spec["mount"]["shield_home_paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(gemini_shields.contains(&".gemini"));
        assert!(gemini_shields.contains(&".agents"));
        let gemini_excludes: Vec<&str> = gemini_spec["mount"]["exclude_globs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for glob in ["skills/", "extensions/", "GEMINI.md", "AGENTS.md", "mcp.json"] {
            assert!(gemini_excludes.contains(&glob), "gemini missing exclude {glob}");
        }

        let gemini_scrubbed: Vec<&str> = gemini_spec["mount"]["scrub_env"]
            .as_array()
            .expect("gemini scrub_env array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for var in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_GEMINI_BASE_URL",
            "GOOGLE_VERTEX_BASE_URL",
            "GOOGLE_GENAI_USE_VERTEXAI",
            "GOOGLE_CLOUD_API_KEY",
            "GOOGLE_CLOUD_ACCESS_TOKEN",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
            "GEMINI_CLI_HOME",
            "GEMINI_CLI_SYSTEM_SETTINGS_PATH",
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH",
            "GEMINI_SYSTEM_MD",
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_OMP_GATEWAY_URL",
            "STEERY_OMP_GATEWAY_HEADER",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_PI_GATEWAY_URL",
            "STEERY_PI_GATEWAY_HEADER",
        ] {
            assert!(
                gemini_scrubbed.contains(&var),
                "gemini missing scrubbed env var {var}"
            );
        }

        let scrubbed: Vec<&str> = mount["scrub_env"]
            .as_array()
            .expect("scrub_env array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for var in [
            "GEMINI_API_KEY",
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_GEMINI_BASE_URL",
            "GOOGLE_VERTEX_BASE_URL",
            "GOOGLE_GENAI_USE_VERTEXAI",
            "GOOGLE_CLOUD_API_KEY",
            "GOOGLE_CLOUD_ACCESS_TOKEN",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
            "ANTIGRAVITY_AGENT",
            "ANTIGRAVITY_AGENTAPI_EXE",
            "ANTIGRAVITY_APP_DATA_DIR",
            "ANTIGRAVITY_CONVERSATION_ID",
            "ANTIGRAVITY_CSRF_TOKEN",
            "ANTIGRAVITY_SERVER_CSRF_TOKEN",
            "ANTIGRAVITY_LS_ADDRESS",
            "ANTIGRAVITY_LS_VERSION",
            "ANTIGRAVITY_PROJECT_ID",
            "ANTIGRAVITY_ROOT_CONVERSATION_ID",
            "ANTIGRAVITY_SOURCE_METADATA",
            "ANTIGRAVITY_TRAJECTORY_ID",
            "AGY_ADC_AUTH",
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_OMP_GATEWAY_URL",
            "STEERY_OMP_GATEWAY_HEADER",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_PI_GATEWAY_URL",
            "STEERY_PI_GATEWAY_HEADER",
        ] {
            assert!(scrubbed.contains(&var), "missing scrubbed env var {var}");
        }
    }

    #[test]
    fn gemini_bundle_scrub_env_neutralizes_ambient_gemini_cli_home_in_root() {
        let spec = bundle_spec(Harness::Gemini);
        let scrubbed: Vec<&str> = spec["mount"]["scrub_env"]
            .as_array()
            .expect("gemini scrub_env array")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(
            scrubbed.contains(&"GEMINI_CLI_HOME"),
            "gemini bundle scrub_env must scrub GEMINI_CLI_HOME"
        );

        let saved = std::env::var_os("GEMINI_CLI_HOME");
        let projected_home = std::path::Path::new("/tmp/steery-bundle-projected-home");
        let host_override = std::path::Path::new("/Users/host/custom-gemini-home");
        unsafe {
            std::env::set_var("GEMINI_CLI_HOME", host_override);
        }
        assert_eq!(
            crate::gemini::root(projected_home),
            host_override.join(".gemini"),
            "unscrubbed ambient GEMINI_CLI_HOME overrides projected HOME"
        );
        // Simulate bundle mount applying every key in `mount.scrub_env`.
        unsafe {
            for var in &scrubbed {
                if *var == "GEMINI_CLI_HOME" {
                    std::env::remove_var(var);
                }
            }
        }
        let resolved = crate::gemini::root(projected_home);
        unsafe {
            match saved {
                Some(v) => std::env::set_var("GEMINI_CLI_HOME", v),
                None => std::env::remove_var("GEMINI_CLI_HOME"),
            }
        }
        assert_eq!(
            resolved,
            projected_home.join(".gemini"),
            "bundled Gemini root() must resolve under projected HOME after scrub_env"
        );
    }
}
