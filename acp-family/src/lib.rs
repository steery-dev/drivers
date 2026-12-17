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

/// Serve the driver for `harness` on standard input and output. Each binary is also the
/// turn mode that its `start` plans (`<binary> turn ...`) and emits its declarative AI bundle
/// mount preset via `<binary> bundle-spec`.
pub async fn serve(harness: Harness) -> std::io::Result<()> {
    match harness {
        Harness::Gemini => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(gemini::drive::Turns::new(), std::env::args().skip(2)).await,
            Some("bundle-spec") => {
                let spec = serde_json::json!({
                    "description": "Isolated Gemini CLI account overlay via projected HOME shielding ~/.gemini.",
                    "recommended_tier": "member",
                    "recommended_lease_mode": "exclusive",
                    "mount": {
                        "project_home": true,
                        "home_overlays": [".gemini"],
                        "shield_home_paths": [".gemini"],
                        "exclude_globs": [
                            "**/antigravity-cli/**",
                            "**/tmp/**",
                            "**/logs/**",
                            "*.jsonl",
                            "*.log",
                            "*.sqlite*",
                            "*.db",
                            "*.db-*"
                        ],
                        "scrub_env": ["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                        "login_command": ["gemini"]
                    }
                });
                println!("{spec}");
                Ok(())
            }
            _ => steery_sdk::serve(|_notifier| gemini::Driver::default()).await,
        },
        Harness::Antigravity => match std::env::args().nth(1).as_deref() {
            Some("turn") => turn::main(antigravity::drive::Turns, std::env::args().skip(2)).await,
            Some("bundle-spec") => {
                let spec = serde_json::json!({
                    "description": "Isolated Antigravity CLI account overlay via projected HOME shielding ~/.gemini/antigravity-cli.",
                    "recommended_tier": "member",
                    "recommended_lease_mode": "exclusive",
                    "mount": {
                        "project_home": true,
                        "home_overlays": [".gemini/antigravity-cli"],
                        "shield_home_paths": [".gemini/antigravity-cli"],
                        "include_paths": [
                            "home/.gemini/antigravity-cli/antigravity-oauth-token",
                            "home/.gemini/antigravity-cli/antigravity-oauth-token-unified",
                            "home/.gemini/antigravity-cli/jetski-standalone-oauth-token",
                            "home/.gemini/antigravity-cli/installation_id",
                            "home/.gemini/antigravity-cli/settings.json",
                            "home/.gemini/antigravity-cli/jetski_state.pbtxt"
                        ],
                        "exclude_globs": [
                            "**/annotations/**",
                            "**/bin/**",
                            "**/brain/**",
                            "**/builtin/**",
                            "**/cache/**",
                            "**/conversations/**",
                            "**/crashes/**",
                            "**/log/**",
                            "**/logs/**",
                            "*.db",
                            "*.db-*",
                            "*.pb",
                            "*.pb.*",
                            "*.sqlite*",
                            "*.jsonl",
                            "*.log",
                            "*.tmp"
                        ],
                        "scrub_env": ["GEMINI_API_KEY", "GOOGLE_API_KEY"],
                        "login_command": ["agy", "login"]
                    }
                });
                println!("{spec}");
                Ok(())
            }
            _ => steery_sdk::serve(antigravity::Driver::new).await,
        },
    }
}
