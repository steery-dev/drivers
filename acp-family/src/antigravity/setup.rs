//! `setup/plan`: what sets Antigravity CLI up for Steery, each an entry the runtime writes
//! and records: Steery's staged ACP MCP config, skill, hook command line, and door address
//! under Steery's own config directory (`<steery_config>/antigravity/`); Steery's hooks as
//! one named group, `/steery` of `~/.gemini/config/hooks.json`; and on remote hosts the
//! folders the runtime names in `trustedWorkspaces` of `<root>/settings.json`. Never writes
//! global `mcp_config.json` or `skills/steery/SKILL.md` so manual sessions stay untouched.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use steery_driver_common::program::{lacks, release_within, version};
use steery_sdk::wire::harness::{Entry, Format, Found, Install, Part, Planned, Setup};

/// Steery's staged ACP `mcpServers` entry under Steery's config folder, passed per launch
/// on Steery-started Antigravity turns.
pub(crate) fn mcp_file(steery_config: &Path) -> PathBuf {
    steery_config.join("antigravity").join("mcp.json")
}

/// Steery's hook command line under Steery's config folder, which a turn this driver runs
/// ([`super::drive`]) gives the permissions Antigravity asks its ACP client for.
pub(crate) fn hook_file(steery_config: &Path) -> PathBuf {
    steery_config.join("antigravity").join("hook")
}

/// The address of the runtime's plugin door under Steery's config folder, which a kept turn
/// this driver runs ([`super::drive`]) dials as the conversation's copy.
pub(crate) fn door_file(steery_config: &Path) -> PathBuf {
    steery_config.join("antigravity").join("door")
}

/// Steery's staged `hooks.json` under Steery's config folder, mounted into each turn's
/// isolated `--gemini-dir` so Steery-started turns run Steery's hooks without inheriting
/// user `~/.gemini/config/` MCPs, skills, rules, plugins, or writing global hooks.
pub(crate) fn hooks_file(steery_config: &Path) -> PathBuf {
    steery_config.join("antigravity").join("hooks.json")
}

/// Steery's staged skill copy under Steery's config folder.
pub(crate) fn skill_file(steery_config: &Path) -> PathBuf {
    steery_config.join("antigravity").join("SKILL.md")
}

/// The plan for this machine, with the person's home `home`, Antigravity's root `root`, and
/// Steery's config folder `steery_config`. Antigravity has no offline check of its sign-in,
/// so the plan asks for none.
pub async fn plan(
    home: &Path,
    root: &Path,
    steery_config: &Path,
    setup: Setup,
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
    found(binary, home, root, steery_config, setup).await
}

/// The plan where `binary` is the `agy` Steery runs.
async fn found(
    binary: PathBuf,
    home: &Path,
    root: &Path,
    steery_config: &Path,
    setup: Setup,
) -> Planned {
    let release = version(&binary).await.as_deref().and_then(release_within);
    let mut notes = Vec::new();
    if release.is_none() {
        notes.push(
            "`--version` named no release, so the driver says nothing about this build.".into(),
        );
    }
    let entries = self::entries(&super::config(home), root, steery_config, &setup);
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

fn entries(_config: &Path, root: &Path, steery_config: &Path, setup: &Setup) -> Vec<Entry> {
    // Stage Steery's ACP HTTP MCP server entry and skill under Steery's own config directory so
    // Steery-started turns pass Steery's MCP server via ACP `mcpServers` without writing global
    // `mcp_config.json` or `skills/steery/SKILL.md`.
    let mut entries = vec![
        Entry {
            path: mcp_file(steery_config),
            format: Format::Json,
            at: None,
            value: json!({
                "type": "http",
                "name": "steery",
                "url": setup.mcp_url,
                "headers": [{"name": "Steery-Harness", "value": "antigravity"}],
            }),
            carries: vec![Part::Mcp],
        },
        Entry {
            path: skill_file(steery_config),
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
            carries: vec![Part::Skill],
        },
    ];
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
        path: hooks_file(steery_config),
        format: Format::Json,
        at: None,
        value: json!({ "steery": Value::Object(group) }),
        carries: vec![Part::Hooks],
    });
    entries.push(Entry {
        path: hook_file(steery_config),
        format: Format::Text,
        at: None,
        value: json!(setup.hook),
        carries: vec![Part::Hooks],
    });
    entries.push(Entry {
        path: door_file(steery_config),
        format: Format::Text,
        at: None,
        value: json!(steery_driver_common::door::strip_url_token(&setup.door)),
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
        };
        let planned = found(agy, &home, &root, &steery_cfg, setup).await;
        let release = planned.found.unwrap().release;
        let minimum = steery_driver_common::program::release_within(super::super::MINIMUM);
        assert!(
            steery_driver_common::program::release_within(&release) >= minimum,
            "the installed agy names its release, at least the oldest this driver reads: {release}"
        );
        assert_eq!((planned.refused, planned.install), (None, None));
        let mut entries = planned.entries.into_iter();
        let mcp = entries.next().unwrap();
        assert_eq!((mcp.path, mcp.at.as_deref()), (mcp_file(&steery_cfg), None));
        assert_eq!(
            mcp.value,
            json!({
                "type": "http",
                "name": "steery",
                "url": "http://127.0.0.1:7777/mcp",
                "headers": [{"name": "Steery-Harness", "value": "antigravity"}],
            })
        );
        let skill = entries.next().unwrap();
        assert_eq!(skill.path, skill_file(&steery_cfg));
        // What setup writes is what the hooks read: one staged `hooks.json` with one entry per
        // declared event under `/steery`, leaving global `~/.gemini/config/hooks.json` untouched.
        let hooks = entries.next().unwrap();
        assert_eq!(
            (hooks.path, hooks.at.as_deref()),
            (hooks_file(&steery_cfg), None)
        );
        let steery_hooks = hooks.value.get("steery").expect("steery hook group");
        for hook in super::super::hooks::table() {
            let command = json!({"type": "command",
                "command": format!("/opt/steery/hook {} || true", hook.event),
                "timeout": hook.waits.unwrap()});
            let handlers = &steery_hooks[&hook.event];
            assert!(
                handlers == &json!([command])
                    || handlers == &json!([{"matcher": "*", "hooks": [command]}]),
                "{handlers}"
            );
        }
        assert_eq!(
            steery_hooks.as_object().unwrap().len(),
            super::super::hooks::EVENTS.len()
        );
        let hook = entries.next().unwrap();
        assert_eq!(
            (hook.path, hook.value),
            (hook_file(&steery_cfg), json!("/opt/steery/hook"))
        );
        let door = entries.next().unwrap();
        assert_eq!(
            (door.path, door.value, door.carries),
            (
                door_file(&steery_cfg),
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
    }
}
