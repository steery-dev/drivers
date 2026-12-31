//! `setup/plan`: what sets Gemini CLI up for Steery, each an entry the runtime writes and
//! records under Steery's own config folder (`<config>/gemini/`): Steery's staged
//! `settings.json` (MCP server + hooks), Steery's skill (`SKILL.md`), the hook command line
//! (`hook`), and the runtime's plugin door address (`door`). Nothing is written into
//! `~/.gemini/` on a person's computer (only `trustedFolders.json` on remote hosts where
//! `setup.trusts` is non-empty).
//!
//! Gemini runs hooks in `settings.json` only in a folder its person trusted (`hookRegistry.ts`,
//! folder trust is on by default). Its `trusted_hooks.json` holds only the hooks of a
//! project's own `.gemini/settings.json`, which it warns about once: Steery's staged system
//! defaults need no entry there.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use steery_driver_common::program::{ask, helper, on_path, release_within, version};
use steery_sdk::wire::harness::{Entry, Format, Found, Install, Part, Planned, Setup};

/// Steery's staged Gemini system-defaults file under Steery's config folder, passed via
/// `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` per launch.
pub(crate) fn staged_settings_file(steery_config: &Path) -> PathBuf {
    steery_config.join("gemini").join("settings.json")
}

/// Steery's staged hook command line under Steery's config folder.
pub(crate) fn staged_hook_file(steery_config: &Path) -> PathBuf {
    steery_config.join("gemini").join("hook")
}

/// Steery's staged plugin door address under Steery's config folder.
pub(crate) fn staged_door_file(steery_config: &Path) -> PathBuf {
    steery_config.join("gemini").join("door")
}

/// Steery's staged skill copy under Steery's config folder.
pub(crate) fn staged_skill_file(steery_config: &Path) -> PathBuf {
    steery_config.join("gemini").join("SKILL.md")
}

/// The oldest Node.js that Gemini CLI's package runs on (its `engines.node`).
const NODE: (u64, u64, u64) = (20, 0, 0);

/// The plan for this machine, with Gemini's root `root` (its `.gemini`) and Steery's config
/// folder `steery_config`. Gemini has no offline check of its sign-in, so the plan asks for
/// none.
pub async fn plan(root: &Path, steery_config: &Path, setup: Setup) -> Planned {
    let Some(binary) = super::binary() else {
        let (install, refused) = match install().await {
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
    found(binary, root, steery_config, setup).await
}

/// The plan where `binary` is the `gemini` Steery runs.
async fn found(binary: PathBuf, root: &Path, steery_config: &Path, setup: Setup) -> Planned {
    let release = version(&binary).await.as_deref().and_then(release_within);
    let mut notes = Vec::new();
    if release.is_none() {
        notes.push(
            "`--version` named no release, so the driver says nothing about this build.".into(),
        );
    }
    let entries = self::entries(root, steery_config, &setup);
    notes.push(
        "Gemini CLI runs Steery's hooks only in a folder that you trust. It asks the first \
         time it opens in a folder."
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

fn entries(root: &Path, steery_config: &Path, setup: &Setup) -> Vec<Entry> {
    let mcp_value = json!({
        "httpUrl": setup.mcp_url,
        "headers": {"Steery-Harness": "gemini"},
        "timeout": u64::from(setup.timeout) * 1_000,
    });
    // Write zero Steery files into Gemini's global folder (`~/.gemini`). Stage Steery's MCP
    // server, hooks, skill, hook command, and door under Steery's own config folder so `start`
    // and `terminal` inject them per launch via `GEMINI_CLI_SYSTEM_DEFAULTS_PATH`.
    let mut hooks_map = Map::new();
    for event in super::hooks::EVENTS.iter() {
        hooks_map.insert(
            event.name.to_owned(),
            json!([{
                "hooks": [{
                    "type": "command",
                    "name": "steery",
                    "command": format!("{} {} || true", setup.hook, event.name),
                    "timeout": u64::from(event.waits) * 1_000,
                }],
            }]),
        );
    }
    let staged_settings = Value::Object(Map::from_iter([
        ("mcpServers".into(), json!({ "steery": mcp_value })),
        ("mcp".into(), json!({ "allowed": ["steery"] })),
        ("hooks".into(), Value::Object(hooks_map)),
    ]));
    let mut entries = vec![
        Entry {
            path: staged_settings_file(steery_config),
            format: Format::Json,
            at: None,
            value: staged_settings,
            carries: vec![Part::Mcp, Part::Hooks],
        },
        Entry {
            path: staged_skill_file(steery_config),
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
            carries: vec![Part::Skill],
        },
        Entry {
            path: staged_hook_file(steery_config),
            format: Format::Text,
            at: None,
            value: json!(setup.hook),
            carries: vec![Part::Hooks],
        },
        Entry {
            path: staged_door_file(steery_config),
            format: Format::Text,
            at: None,
            value: json!(steery_driver_common::door::strip_url_token(&setup.door)),
            carries: vec![Part::Plugin],
        },
    ];
    // Gemini runs the hooks of `settings.json` only in a folder its person trusted: on a
    // host made for its conversations nobody answers its trust prompt, so the folders the
    // runtime names are trusted as their person would (`trust.ts`, `TrustLevel`).
    let trusted = root.join("trustedFolders.json");
    entries.extend(setup.trusts.iter().filter_map(|folder| {
        let key = folder.to_str()?.replace('~', "~0").replace('/', "~1");
        Some(Entry {
            path: trusted.clone(),
            format: Format::Json,
            at: Some(format!("/{key}")),
            value: json!("TRUST_FOLDER"),
            carries: Vec::new(),
        })
    }));
    entries
}

/// npm's global install of Gemini CLI, where `npm` and a Node.js new enough are here.
/// Where not, why, in one line.
async fn install() -> Result<Install, String> {
    let mut why: Vec<String> = on_path("npm")
        .is_none()
        .then(|| "`npm` is not on PATH".to_owned())
        .into_iter()
        .collect();
    why.extend(node_lacks().await);
    if !why.is_empty() {
        return Err(format!(
            "Gemini CLI's installer needs Node.js 20 or newer and npm ({})",
            why.join("; ")
        ));
    }
    let package = super::PACKAGE;
    Ok(Install {
        argv: vec!["npm".into(), "install".into(), "-g".into(), package.into()],
        about: format!(
            "npm installs the package {package} into npm's global folder: npm install -g {package}"
        ),
    })
}

/// Why `node` cannot run Gemini CLI: not on `PATH`, older than [`NODE`], or a
/// `--version` that failed or named no release. None where `node` is new enough.
async fn node_lacks() -> Option<String> {
    let Some(node) = on_path("node") else {
        return Some("`node` is not on PATH".into());
    };
    let mut command = helper(&node);
    command.arg("--version");
    let answer = match ask(command).await {
        Ok(answer) => answer,
        Err(why) => return Some(format!("`node --version` {why}")),
    };
    if answer.code != Some(0) {
        return Some(format!(
            "`node --version` exited {}",
            answer
                .code
                .map_or("by signal".to_owned(), |code| code.to_string())
        ));
    }
    let said = String::from_utf8_lossy(&answer.stdout).trim().to_owned();
    match release_within(&said) {
        None => Some(format!(
            "`node --version` said `{said}`, which names no release"
        )),
        Some(release) if release < NODE => Some(format!("`node` is {said}")),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn gemini_is_pointed_at_steery_in_its_own_spelling() {
        // A stand-in that answers `--version` as Gemini CLI 0.67.0 does, so the plan reads
        // no Gemini of this machine's own.
        let place = std::env::temp_dir().join(format!("steery-gemini-plan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&place);
        let gemini = place.join("gemini");
        std::fs::create_dir_all(&place).unwrap();
        std::fs::write(&gemini, "#!/bin/sh\necho 0.67.0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&gemini, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = place.join(".gemini");
        let steery_config = place.join(".config/steery");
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
        let planned = found(gemini.clone(), &root, &steery_config, setup).await;
        let found_info = planned.found.unwrap();
        assert_eq!(
            (found_info.release.as_str(), found_info.root.as_path()),
            ("0.67.0", root.as_path())
        );
        assert_eq!((planned.refused, planned.install), (None, None));
        assert!(planned.needs.is_empty());
        let trust = planned
            .entries
            .iter()
            .find(|entry| entry.path == root.join("trustedFolders.json"))
            .expect("trustedFolders.json");
        assert_eq!(trust.at.as_deref(), Some("/~1home~1daytona~1work"));
        assert_eq!(trust.value, json!("TRUST_FOLDER"));

        // On a person's computer (empty trusts), setup writes zero Steery files into ~/.gemini/.
        let isolated = found(
            gemini,
            &root,
            &steery_config,
            Setup {
                mcp_url: "http://127.0.0.1:7777/mcp".into(),
                skill: "# Steery".into(),
                hook: "/opt/steery/hook".into(),
                door: "http://127.0.0.1:7777/door".into(),
                release: "1.0.0".into(),
                timeout: 600,
                trusts: Vec::new(),
                ask: Vec::new(),
            },
        )
        .await;
        assert!(
            isolated
                .entries
                .iter()
                .all(|entry| !entry.path.starts_with(&root)),
            "no global ~/.gemini entries are written: {:?}",
            isolated.entries
        );
        let staged_settings = isolated
            .entries
            .iter()
            .find(|entry| entry.path == staged_settings_file(&steery_config))
            .expect("staged settings.json");
        assert_eq!(
            staged_settings.value["mcpServers"]["steery"]["httpUrl"],
            json!("http://127.0.0.1:7777/mcp")
        );
        for hook in super::super::hooks::table() {
            assert_eq!(
                staged_settings.value["hooks"][&hook.event][0]["hooks"][0]["command"],
                json!(format!("/opt/steery/hook {} || true", hook.event))
            );
        }
        assert!(
            isolated
                .entries
                .iter()
                .any(|entry| entry.path == staged_hook_file(&steery_config))
        );
        assert!(
            isolated
                .entries
                .iter()
                .any(|entry| entry.path == staged_door_file(&steery_config))
        );
        assert!(
            isolated
                .entries
                .iter()
                .any(|entry| entry.path == staged_skill_file(&steery_config))
        );
        let _ = std::fs::remove_dir_all(&place);
    }
}
