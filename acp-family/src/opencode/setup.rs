//! `setup/plan`: what sets OpenCode 2 up for Steery, each an entry the runtime writes and
//! records: Steery's MCP server in the global `opencode.json`, Steery's skill in the global
//! `skills` folder, Steery's plugin in the global `plugin` folder, which OpenCode loads in
//! every server process and which dials the runtime's door, and Steery's hook command line,
//! in a file of its own that the turns this driver starts read. OpenCode's agents allow every
//! tool unless a person denies one, so Steery's tools need no approval entry, and OpenCode
//! runs no hook command itself.

use std::path::{Path, PathBuf};

use serde_json::json;
use steery_sdk::Error;
use steery_sdk::wire::harness::{Entry, Format, Found, Part, Planned, Setup};

use super::place::{self, Place};

/// Steery's MCP server, as the entry names it.
const SERVER: &str = "steery";

/// Steery's plugin for OpenCode, the door's address in a placeholder inside a string literal.
const PLUGIN: &str = include_str!("../../plugin/opencode.ts");

/// Steery's hook command line in OpenCode's global config folder (used when `track_external`
/// is true or on older protocols).
pub(crate) fn hook_file(config: &Path) -> PathBuf {
    config.join(SERVER).join("hook")
}

/// Steery-owned folder holding per-launch OpenCode files (`plugin`, `skills`, `hook`,
/// `launch.json`) so Steery-started turns run with zero files in `~/.config/opencode` when
/// `track_external` is false.
pub(crate) fn launch_dir(steery_config: &Path) -> PathBuf {
    steery_config.join("opencode")
}

/// Steery's hook command line stored under Steery's own config folder.
pub(crate) fn steery_hook_file(steery_config: &Path) -> PathBuf {
    launch_dir(steery_config).join("hook")
}

/// Per-launch OpenCode configuration overlay merged into `OPENCODE_CONFIG_CONTENT` when
/// global OpenCode entries are absent.
pub(crate) fn launch_config_file(steery_config: &Path) -> PathBuf {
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

/// The plan for this machine. Whether the release found is one Steery speaks to is the
/// runtime's to say, from `initialize`'s minimum.
pub(crate) async fn plan(
    place: &Place,
    steery_config: &Path,
    setup: Setup,
    protocol: u32,
) -> Result<Planned, Error> {
    let (second, first) = place::binary(place).await;
    let Some(binary) = second else {
        let mut notes = vec![match &first {
            Some(first) => format!(
                "OpenCode {} is installed at {}. Steery reads OpenCode 2 only. OpenCode 2's \
                 first run adds its own tables to the same database and keeps OpenCode 1's.",
                first.release.as_deref().unwrap_or("of an unnamed release"),
                first.path.display()
            ),
            None => "Not installed here. The driver found no executable. A configuration \
                     directory does not prove that an executable is installed."
                .into(),
        }];
        if let Some(first) = &first
            && first.path.parent() == Some(place.installer_folder().as_path())
        {
            notes.push(format!(
                "The installer replaces {}: OpenCode 1 is not there afterwards.",
                first.path.display()
            ));
        }
        let (install, refused) = match place::install() {
            Ok(install) => (Some(install), None),
            Err(why) => (None, Some(why)),
        };
        return Ok(Planned {
            found: None,
            refused,
            entries: Vec::new(),
            notes,
            install,
            needs: Vec::new(),
        });
    };
    let mut notes = Vec::new();
    if binary.release.is_none() {
        notes.push(
            "`--version` named no release, so the driver says nothing about this build.".into(),
        );
    }
    if let Some(first) = &first {
        notes.push(format!(
            "OpenCode {} at {} is ahead on PATH. A person who types `opencode` runs it, and \
             Steery does not read its conversations.",
            first.release.as_deref().unwrap_or("1"),
            first.path.display()
        ));
    }
    let plugin = plugin(&setup.door)?;
    let external =
        steery_driver_common::program::should_track_external(protocol, setup.track_external);
    let settings = place.config.join("opencode.json");
    if external {
        notes.extend(strict(&settings));
    }
    // One MCP client serves every conversation, so the entry names the harness alone and
    // each call's `_meta` the conversation (`identity.call_meta`). OpenCode counts an MCP
    // timeout in milliseconds.
    let mcp_server = json!({
        "type": "remote",
        "url": setup.mcp_url,
        "headers": {"Steery-Harness": "opencode"},
        "timeout": {"execution": u64::from(setup.timeout) * 1000},
    });
    let launch = launch_dir(steery_config);
    let launch_plugin = launch.join("plugin/steery.ts");
    let launch_skills = launch.join("skills");
    let mut entries = vec![
        Entry {
            path: launch_skills.join("steery/SKILL.md"),
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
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
            value: json!(setup.hook),
            carries: vec![Part::Hooks],
        },
        Entry {
            path: launch_config_file(steery_config),
            format: Format::Json,
            at: None,
            value: json!({
                "mcp": { "servers": { SERVER: mcp_server } },
                "plugins": [format!("file://{}", launch_plugin.display())],
                "skills": [launch_skills.to_string_lossy()],
            }),
            carries: vec![Part::Mcp, Part::Plugin, Part::Skill],
        },
    ];
    if external {
        entries.extend([
            Entry {
                path: settings,
                format: Format::Json,
                at: Some(format!("/mcp/servers/{SERVER}")),
                value: mcp_server,
                carries: vec![Part::Mcp],
            },
            Entry {
                path: place.config.join("skills/steery/SKILL.md"),
                format: Format::Text,
                at: None,
                value: json!(setup.skill),
                carries: vec![Part::Skill],
            },
            Entry {
                path: place.config.join("plugin/steery.ts"),
                format: Format::Text,
                at: None,
                value: json!(plugin),
                carries: vec![Part::Plugin],
            },
            Entry {
                path: hook_file(&place.config),
                format: Format::Text,
                at: None,
                value: json!(setup.hook),
                carries: vec![Part::Hooks],
            },
        ]);
    }
    Ok(Planned {
        found: Some(Found {
            binary: binary.path,
            release: binary.release.unwrap_or_default(),
            root: place.config.clone(),
        }),
        refused: None,
        entries,
        notes,
        install: None,
        needs: Vec::new(),
    })
}

/// A line where `opencode.json` holds comments or trailing commas, which OpenCode reads and
/// a JSON writer does not.
fn strict(settings: &Path) -> Option<String> {
    let text = std::fs::read_to_string(settings).ok()?;
    if serde_json::from_str::<serde_json::Value>(&text).is_ok()
        || crate::jsonc::parse(&text).is_err()
    {
        return None;
    }
    Some(format!(
        "{} holds comments or trailing commas. Steery writes JSON only, so it cannot add its \
         server there until they are gone.",
        settings.display()
    ))
}
