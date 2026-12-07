//! `setup/plan`: what sets Antigravity CLI up for Steery, each an entry the runtime writes
//! and records, all in `~/.gemini/config/`, which Antigravity's app and IDE read too:
//! Steery's MCP server under `/mcpServers/steery` of `mcp_config.json`; Steery's hooks as
//! one named group, `/steery` of `hooks.json`, one hook per event Steery reads
//! ([`super::hooks::EVENTS`]); Steery's skill in `skills/steery/SKILL.md`. And the folders
//! the runtime names, in `trustedWorkspaces` of `<root>/settings.json`, and Steery's hook
//! command line in `<root>/steery/hook`, which a turn this driver runs asks at a permission.
//!
//! Antigravity runs the hooks and MCP servers of these files in any folder, trusted or not
//! (seen in runs with `-p` in folders never trusted); its terminal asks once whether to
//! trust a folder before it opens a conversation there.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use steery_driver_common::program::{lacks, release_within, version};
use steery_sdk::wire::harness::{Entry, Format, Found, Install, Part, Planned, Setup};

/// Steery's hook command line, which a turn this driver runs ([`super::drive`]) gives the
/// permissions Antigravity asks its ACP client for. Antigravity reads nothing under its
/// root's `steery`.
pub(crate) fn hook_file(root: &Path) -> PathBuf {
    root.join("steery").join("hook")
}

/// The address of the runtime's plugin door, which a kept turn this driver runs
/// ([`super::drive`]) dials as the conversation's copy. Antigravity reads nothing under its
/// root's `steery`.
pub(crate) fn door_file(root: &Path) -> PathBuf {
    root.join("steery").join("door")
}

/// The plan for this machine, with the person's home `home`, Antigravity's root `root`, and
/// Steery's config folder `steery_config`. Antigravity has no offline check of its sign-in,
/// so the plan asks for none.
pub async fn plan(
    home: &Path,
    root: &Path,
    steery_config: &Path,
    setup: Setup,
    protocol: u32,
) -> Planned {
    let Some(binary) = super::binary(home) else {
        let (install, refused) = match install() {
            Ok(install) => (Some(install), None),
            Err(why) => (None, Some(why)),
        };
        return Planned {
            found: None,
            refused,
            entries: Vec::new(),
            notes: vec![
                "Not installed here. The driver found no executable. A configuration directory \
                 does not prove that an executable is installed."
                    .into(),
            ],
            install,
            needs: Vec::new(),
        };
    };
    found(binary, home, root, steery_config, setup, protocol).await
}

/// The plan where `binary` is the `agy` Steery runs.
async fn found(
    binary: PathBuf,
    home: &Path,
    root: &Path,
    steery_config: &Path,
    setup: Setup,
    protocol: u32,
) -> Planned {
    let release = version(&binary).await.as_deref().and_then(release_within);
    let mut notes = Vec::new();
    if release.is_none() {
        notes.push(
            "`--version` named no release, so the driver says nothing about this build.".into(),
        );
    }
    let entries = self::entries(&super::config(home), root, steery_config, &setup, protocol);
    notes.push(
        "Antigravity's app and IDE read the same MCP servers, hooks and skills as its CLI.".into(),
    );
    notes.push(
        "Live reaches an Antigravity window only where it started with \
         `ANTIGRAVITY_SERVER_CSRF_TOKEN`, as Steery's terminal command starts it. Any other \
         window's server takes no request from outside it, so `say` is refused `no-door`."
            .into(),
    );
    Planned {
        found: Some(Found {
            binary,
            release: release.map_or_else(String::new, |(major, minor, patch)| {
                format!("{major}.{minor}.{patch}")
            }),
            root: root.to_path_buf(),
        }),
        refused: None,
        entries,
        notes,
        install: None,
        needs: Vec::new(),
    }
}

fn entries(
    config: &Path,
    root: &Path,
    steery_config: &Path,
    setup: &Setup,
    protocol: u32,
) -> Vec<Entry> {
    let external =
        steery_driver_common::program::should_track_external(protocol, setup.track_external);
    // `serverUrl` is the streamable HTTP transport, the only remote one Antigravity speaks.
    // Its MCP client serves every conversation, so the header names the harness alone.
    // `timeoutSeconds` bounds the connection and each call.
    let mut entries = vec![Entry {
        path: config.join("mcp_config.json"),
        format: Format::Json,
        at: Some("/mcpServers/steery".into()),
        value: json!({
            "serverUrl": setup.mcp_url,
            "headers": {"Steery-Harness": "antigravity"},
            "timeoutSeconds": setup.timeout,
        }),
        carries: vec![Part::Mcp],
    }];
    // Global skill is written only when external tracking is enabled; otherwise the runtime
    // delivers the skill to Steery-started runs and leaves manual sessions untouched.
    if external {
        entries.push(Entry {
            path: config.join("skills/steery/SKILL.md"),
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
            carries: vec![Part::Skill],
        });
    } else {
        entries.push(Entry {
            path: steery_config.join("antigravity/SKILL.md"),
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
            carries: vec![Part::Skill],
        });
    }
    // One group of Steery's own beside the person's groups, so the person can switch it off
    // with its `enabled`. A tool's event matches every tool (`*`). Antigravity hands the
    // command to a shell, so a hook whose command cannot run (a machine mid-upgrade, a filled
    // disk) exits 0 and says nothing, as an answer of nothing does. Its `timeout` is in
    // seconds.
    let group: Map<String, Value> = super::hooks::EVENTS
        .iter()
        .map(|event| {
            let hook = json!({
                "type": "command",
                "command": format!("{} {} || true", setup.hook, event.name),
                "timeout": event.waits,
            });
            let handlers = if event.matched {
                json!([{"matcher": "*", "hooks": [hook]}])
            } else {
                json!([hook])
            };
            (event.name.to_owned(), handlers)
        })
        .collect();
    entries.push(Entry {
        path: config.join("hooks.json"),
        format: Format::Json,
        at: Some("/steery".into()),
        value: Value::Object(group),
        carries: vec![Part::Hooks],
    });
    entries.push(Entry {
        path: hook_file(root),
        format: Format::Text,
        at: None,
        value: json!(setup.hook),
        carries: vec![Part::Hooks],
    });
    entries.push(Entry {
        path: door_file(root),
        format: Format::Text,
        at: None,
        value: json!(setup.door),
        carries: vec![Part::Plugin],
    });
    // Antigravity's terminal asks whether to trust a folder before it opens a conversation
    // there; on a host made for its conversations nobody answers, so the folders the runtime
    // names are trusted as their person would, by the real path it writes.
    let settings = root.join("settings.json");
    entries.extend(setup.trusts.iter().map(|folder| Entry {
        path: settings.clone(),
        format: Format::Json,
        at: Some("/trustedWorkspaces/-".into()),
        value: json!(folder.canonicalize().unwrap_or_else(|_| folder.clone())),
        carries: Vec::new(),
    }));
    entries
}

/// Antigravity's own installer, where `bash` and `curl` are here: it puts `agy` in
/// `~/.local/bin` and adds that folder to the shell's profile. Where not, why, in one line.
fn install() -> Result<Install, String> {
    if let Some(why) = lacks(&["bash", "curl"]) {
        return Err(format!("Antigravity's installer {why}"));
    }
    let line = "curl -fsSL https://antigravity.google/cli/install.sh | bash";
    Ok(Install {
        argv: vec!["bash".into(), "-c".into(), line.into()],
        about: format!(
            "Antigravity CLI's own installer. It installs agy into ~/.local/bin: {line}"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Antigravity CLI as its installer put it here: 1.5.5 on the machine that recorded the
    /// corpus, newer wherever it updated since.
    fn agy() -> Option<PathBuf> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        steery_driver_common::program::executable(home.join(".local/bin/agy"))
    }

    #[tokio::test]
    async fn antigravity_is_pointed_at_steery_in_its_own_spelling() {
        let Some(agy) = agy() else {
            eprintln!("skipped: no ~/.local/bin/agy here");
            return;
        };
        let home = std::env::temp_dir().join("steery-antigravity-plan");
        let root = super::super::root(&home);
        let config = super::super::config(&home);
        let steery_cfg = home.join(".config/steery");
        let setup = Setup {
            mcp_url: "http://127.0.0.1:7777/mcp".into(),
            skill: "# Steery".into(),
            hook: "/opt/steery/hook".into(),
            door: "http://127.0.0.1:7777/door".into(),
            release: "1.0.0".into(),
            timeout: 600,
            trusts: vec!["/home/daytona/work".into()],
            ask: Vec::new(),
            track_external: true,
        };
        let planned = found(
            agy.clone(),
            &home,
            &root,
            &steery_cfg,
            setup.clone(),
            steery_sdk::TRACK_EXTERNAL,
        )
        .await;
        let release = planned.found.unwrap().release;
        let minimum = steery_driver_common::program::release_within(super::super::MINIMUM);
        assert!(
            steery_driver_common::program::release_within(&release) >= minimum,
            "the installed agy names its release, at least the oldest this driver reads: {release}"
        );
        assert_eq!((planned.refused, planned.install), (None, None));
        let mut entries = planned.entries.into_iter();
        let mcp = entries.next().unwrap();
        assert_eq!(
            (mcp.path, mcp.at.as_deref()),
            (config.join("mcp_config.json"), Some("/mcpServers/steery"))
        );
        assert_eq!(
            mcp.value,
            json!({"serverUrl": "http://127.0.0.1:7777/mcp",
                   "headers": {"Steery-Harness": "antigravity"}, "timeoutSeconds": 600})
        );
        let skill = entries.next().unwrap();
        assert_eq!(skill.path, config.join("skills/steery/SKILL.md"));
        // What setup writes is what the hooks read: one hook per declared event.
        let hooks = entries.next().unwrap();
        assert_eq!(
            (hooks.path, hooks.at.as_deref()),
            (config.join("hooks.json"), Some("/steery"))
        );
        for hook in super::super::hooks::table(steery_sdk::TRACK_EXTERNAL) {
            let command = json!({"type": "command",
                "command": format!("/opt/steery/hook {} || true", hook.event),
                "timeout": hook.waits.unwrap()});
            let handlers = &hooks.value[&hook.event];
            assert!(
                handlers == &json!([command])
                    || handlers == &json!([{"matcher": "*", "hooks": [command]}]),
                "{handlers}"
            );
        }
        assert_eq!(
            hooks.value.as_object().unwrap().len(),
            super::super::hooks::EVENTS.len()
        );
        let hook = entries.next().unwrap();
        assert_eq!(
            (hook.path, hook.value),
            (root.join("steery/hook"), json!("/opt/steery/hook"))
        );
        let door = entries.next().unwrap();
        assert_eq!(
            (door.path, door.value, door.carries),
            (
                root.join("steery/door"),
                json!("http://127.0.0.1:7777/door"),
                vec![Part::Plugin]
            )
        );
        let trust = entries.next().unwrap();
        assert_eq!(
            (trust.path, trust.at.as_deref(), trust.value),
            (
                root.join("settings.json"),
                Some("/trustedWorkspaces/-"),
                json!("/home/daytona/work")
            )
        );
        assert!(entries.next().is_none());
        // With track_external=false, no global SKILL.md is written.
        let isolated = found(
            agy,
            &home,
            &root,
            &steery_cfg,
            Setup {
                track_external: false,
                ..setup
            },
            steery_sdk::TRACK_EXTERNAL,
        )
        .await;
        assert!(
            !isolated
                .entries
                .iter()
                .any(|entry| entry.path == config.join("skills/steery/SKILL.md"))
        );
        assert!(
            isolated
                .entries
                .iter()
                .any(|entry| entry.path == steery_cfg.join("antigravity/SKILL.md"))
        );
    }
}
