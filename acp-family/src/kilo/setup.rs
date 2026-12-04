//! `setup/plan`: what sets Kilo up for Steery: Steery's skill, in its global folder's
//! `skills`; Steery's MCP server, under `mcp` in its global `kilo.json`, a file Kilo
//! merges with the person's own `kilo.jsonc`; Steery's plugin, in its global folder's
//! `plugin`, which Kilo loads in every process and which dials the runtime's door; and
//! Steery's hook command line, in a file of its own that the turns this driver starts read.
//! Kilo runs no hook command itself.

use std::path::{Path, PathBuf};

use serde_json::json;
use steery_driver_common::program::{self, release_within};
use steery_sdk::Error;
use steery_sdk::wire::harness::{Entry, Format, Found, Install, Part, Planned, Setup};

use super::calls::STEERY;

/// Steery's plugin for Kilo, the door's address in a placeholder inside a string literal.
const PLUGIN: &str = include_str!("../../plugin/kilo.ts");

/// Kilo's installer, as its docs give it: it puts `kilo` in `~/.kilo/bin`.
const INSTALLER: &str = "curl -fsSL https://kilo.ai/cli/install | bash";

/// Kilo's executable: the first `kilo` on `PATH`, else the one its installer put in
/// `~/.kilo/bin`.
pub fn binary(home: &Path) -> Option<PathBuf> {
    program::on_path("kilo").or_else(|| program::executable(home.join(".kilo/bin/kilo")))
}

/// Steery's hook command line in Kilo's global config folder (used when `track_external` is
/// true or on older protocols).
pub fn hook_file(config: &Path) -> PathBuf {
    config.join(STEERY).join("hook")
}

/// Steery-owned folder holding per-launch Kilo files (`plugin`, `skills`, `hook`,
/// `launch.json`) so Steery-started turns run with zero files in `~/.config/kilo` when
/// `track_external` is false.
pub fn launch_dir(steery_config: &Path) -> PathBuf {
    steery_config.join("kilo")
}

/// Steery's hook command line stored under Steery's own config folder.
pub fn steery_hook_file(steery_config: &Path) -> PathBuf {
    launch_dir(steery_config).join("hook")
}

/// Per-launch Kilo configuration overlay merged into `KILO_CONFIG_CONTENT` when global Kilo
/// entries are absent.
pub fn launch_config_file(steery_config: &Path) -> PathBuf {
    launch_dir(steery_config).join("launch.json")
}

/// Steery's plugin with the door's address filled in.
fn plugin(door: &str) -> Result<String, Error> {
    if door.is_empty() || door.contains(['"', '\\', '\n', '\r']) {
        return Err(Error::invalid(format!(
            "this door cannot be written into a string literal: {door}"
        )));
    }
    Ok(PLUGIN.replace("__STEERY_DOOR__", door))
}

pub async fn plan(
    home: &Path,
    data: &Path,
    config: &Path,
    steery_config: &Path,
    asked: Setup,
    protocol: u32,
) -> Result<Planned, Error> {
    let Some(binary) = binary(home) else {
        return Ok(Planned {
            install: Some(Install {
                argv: vec!["sh".into(), "-c".into(), INSTALLER.into()],
                about: format!(
                    "Run `{INSTALLER}`, Kilo's installer, which puts `kilo` in ~/.kilo/bin."
                ),
            }),
            found: None,
            refused: None,
            entries: Vec::new(),
            notes: Vec::new(),
            needs: Vec::new(),
        });
    };
    let Some(release) = program::version(&binary)
        .await
        .as_deref()
        .and_then(release_within)
        .map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"))
    else {
        return Ok(Planned {
            refused: Some(format!(
                "{} --version did not say its release",
                binary.display()
            )),
            found: None,
            entries: Vec::new(),
            notes: Vec::new(),
            install: None,
            needs: Vec::new(),
        });
    };
    let plugin = plugin(&asked.door)?;
    let external = program::should_track_external(protocol, asked.track_external);
    // One MCP client serves every conversation of a Kilo process, so no header can name a
    // conversation.
    let mcp_server = json!({
        "type": "remote",
        "url": asked.mcp_url,
        "oauth": false,
        "timeout": u64::from(asked.timeout) * 1000,
    });
    let launch = launch_dir(steery_config);
    let launch_plugin = launch.join("plugin/steery.ts");
    let launch_skills = launch.join("skills");
    let mut entries = vec![
        Entry {
            path: launch_skills.join(STEERY).join("SKILL.md"),
            format: Format::Text,
            at: None,
            value: json!(asked.skill),
            carries: vec![Part::Skill],
        },
        Entry {
            path: launch_plugin.clone(),
            format: Format::Text,
            at: None,
            value: json!(plugin),
            carries: vec![Part::Plugin],
        },
        Entry {
            path: steery_hook_file(steery_config),
            format: Format::Text,
            at: None,
            value: json!(asked.hook),
            carries: vec![Part::Hooks],
        },
        Entry {
            path: launch_config_file(steery_config),
            format: Format::Json,
            at: None,
            value: json!({
                "mcp": { STEERY: mcp_server },
                "plugin": [format!("file://{}", launch_plugin.display())],
                "skills": { "paths": [launch_skills.to_string_lossy()] },
            }),
            carries: vec![Part::Mcp, Part::Plugin, Part::Skill],
        },
    ];
    if external {
        entries.extend([
            Entry {
                path: config.join("skills").join(STEERY).join("SKILL.md"),
                format: Format::Text,
                at: None,
                value: json!(asked.skill),
                carries: vec![Part::Skill],
            },
            Entry {
                path: config.join("plugin").join("steery.ts"),
                format: Format::Text,
                at: None,
                value: json!(plugin),
                carries: vec![Part::Plugin],
            },
            Entry {
                path: config.join("kilo.json"),
                format: Format::Json,
                at: Some(format!("/mcp/{STEERY}")),
                value: mcp_server,
                carries: vec![Part::Mcp],
            },
            Entry {
                path: hook_file(config),
                format: Format::Text,
                at: None,
                value: json!(asked.hook),
                carries: vec![Part::Hooks],
            },
        ]);
    }
    Ok(Planned {
        found: Some(Found {
            binary,
            release,
            root: data.to_path_buf(),
        }),
        refused: None,
        entries,
        notes: Vec::new(),
        install: None,
        needs: Vec::new(),
    })
}
