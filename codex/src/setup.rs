//! `setup/plan`: what sets Codex up for Steery, each an entry the runtime writes and
//! records: Steery's MCP server in `config.toml`, its tools approved, Steery's skill, the
//! rule that runs `steery` outside Codex's sandbox, one hook group per moment in
//! `hooks.json` beside the person's own, and the trust a Steery hook its person already
//! trusted lost by moving.
//!
//! Codex asks before an MCP tool runs unless the server's entry approves it, and under
//! `approval_policy = "never"` (every turn Steery starts) asking is refusing: "MCP tool
//! call requires approval, but approval policy is never" (2026-10-27, every Steery tool).
//! Steery's tools are Steery's to rule on, so its entry approves them all.
//!
//! Codex's macOS sandbox denies `com.apple.securityd.xpc`, so a `steery` run inside it
//! cannot reach this Mac's Secure Enclave key and refuses every command (2026-10-27).
//! A command a rule `allow`s runs outside the sandbox; Steery's rule allows `steery`.
//!
//! Codex runs a hook only while `config.toml` holds, under `[hooks.state."<file>:<event>:
//! <group>:<hook>"]`, a `trusted_hash` equal to the hook's current hash, and the key is a
//! position: another tool's group put ahead of Steery's moves Steery's down one place, not
//! a byte of it changed, and Codex reads it as modified and runs none of it (`dcg`, on
//! `PreToolUse`, 2026-09-24). The person's decision was about the content, so a Steery
//! hook whose current hash a record on the same file and event already trusts has that
//! trust written again where it now stands. Nothing is trusted that was not before, and
//! Codex is asked (`hooks/list`), never imitated.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use steery_driver_common::program::{release_within, version};
use steery_driver_common::signed::Known;
use steery_sdk::Error;
use steery_sdk::wire::harness::{Entry, Format, Found, Need, Part, Planned, Setup};

use crate::appserver::AppServer;
use crate::hooks;

/// How long Codex's app server has to list its hooks.
const LIST_WITHIN: Duration = Duration::from_secs(15);

/// Codex's rule that runs `steery` outside its sandbox, without asking.
const RULE: &str = "prefix_rule(pattern=[\"steery\"], decision=\"allow\", justification=\"Steery's CLI signs with this machine's Keychain key, which Codex's sandbox cannot reach\")\n";

/// Steery's per-launch MCP configuration for Codex, stored under Steery's own config folder
/// so Steery-started turns attach Steery's MCP server without writing `mcp_servers.steery`
/// into global `config.toml` when `track_external` is false.
pub(crate) fn mcp_file(config: &Path) -> PathBuf {
    config.join("codex/mcp.json")
}

/// Steery's plugin door address for kept Codex turns, stored under Steery's config folder.
pub(crate) fn door_file(config: &Path) -> PathBuf {
    config.join("codex/door")
}

/// The plan for this machine; where `needs` (protocol 5) and `codex login status` says Codex
/// is not logged in, its sign-in ([`crate::sign_in::need`]).
pub async fn plan(
    home: &Path,
    steery_config: &Path,
    setup: Setup,
    protocol: u32,
) -> Result<Planned, Error> {
    let needs = protocol >= steery_driver_common::program::NEEDS;
    let root = match crate::home::root(home) {
        Ok(root) => root,
        Err(why) => {
            return Ok(Planned {
                found: None,
                refused: Some(why),
                entries: Vec::new(),
                notes: Vec::new(),
                install: None,
                needs: Vec::new(),
            });
        }
    };
    let Some(binary) = crate::home::binary() else {
        let (install, refused) = match crate::home::install() {
            Ok(install) => (Some(install), None),
            Err(why) => (None, Some(why)),
        };
        return Ok(Planned {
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
        });
    };
    let mut notes = Vec::new();
    let release = release(&binary).await;
    if release.is_none() {
        notes.push(
            "`--version` named no release, so the driver says nothing about this build.".into(),
        );
    }
    notes.extend(crate::home::others_note(&binary));
    let config = root.join("config.toml");
    let mut entries = static_entries(&root, steery_config, &setup, protocol);
    let lacks = async { needs && lacks(&SIGNED, crate::drive::signed_in(&binary, &root).await) };
    let (hooks, lacks) = tokio::join!(steery_hooks(&binary, &root, &setup.hook), lacks);
    let mut asked = Vec::new();
    asked.extend(match needs {
        true => sign_in_need(lacks, asking(protocol, &setup)),
        false => None,
    });
    match hooks {
        Ok(hooks) => {
            entries.extend(hooks.carried.into_iter().map(|(key, hash)| Entry {
                path: config.clone(),
                format: Format::Toml,
                at: Some(format!("hooks.state.{}.trusted_hash", quoted(&key))),
                value: json!(hash),
                carries: vec![Part::Hooks],
            }));
            match (hooks.untrusted.is_empty(), needs) {
                (true, _) => {}
                (false, true) => asked.push(crate::trust::need()),
                (false, false) => notes.push(
                    "Codex runs no hook that a person has not trusted. Open `/hooks` inside \
                     Codex once and trust the Steery entries. Until then, Codex hands nothing \
                     over, and a Steery turn cannot ask its person for more permissions."
                        .into(),
                ),
            }
        }
        Err(why) => notes.push(format!(
            "Codex did not list its hooks ({why}). The driver did not restore the trust that a \
             moved Steery hook lost, and cannot say which Steery hooks Codex runs."
        )),
    }
    Ok(Planned {
        found: Some(Found {
            binary,
            release: release.unwrap_or_default(),
            root,
        }),
        refused: None,
        entries,
        notes,
        install: None,
        needs: asked,
    })
}

pub(crate) fn mcp_entry(url: &str, headers: serde_json::Value, timeout: Option<u64>) -> serde_json::Value {
    let mut entry = json!({
        "url": url,
        "default_tools_approval_mode": "approve",
        "http_headers": headers,
    });
    if let Some(timeout) = timeout {
        entry["tool_timeout_sec"] = json!(timeout);
    }
    entry
}

/// The entries planned without running Codex: Steery's per-launch MCP file, the sandbox
/// rule, hooks, and — only when `should_track_external` is true — global `mcp_servers.steery`
/// in `config.toml` and `skills/steery/SKILL.md`.
fn static_entries(root: &Path, steery_config: &Path, setup: &Setup, protocol: u32) -> Vec<Entry> {
    let hooks_file = root.join("hooks.json");
    let config = root.join("config.toml");
    let external =
        steery_driver_common::program::should_track_external(protocol, setup.track_external);
    // Codex ends a tool call at 300 seconds unless the server's entry says otherwise.
    // A Codex table is a URL and has nowhere to put a transport. Its one MCP client
    // serves every thread, so the header names the harness alone and each call's
    // `_meta` the conversation (`identity.call_meta`).
    let mcp_value = mcp_entry(
        &setup.mcp_url, json!({"Steery-Harness": "codex"}), Some(u64::from(setup.timeout)),
    );
    let mut entries = vec![
        Entry {
            path: mcp_file(steery_config),
            format: Format::Json,
            at: None,
            value: mcp_value.clone(),
            carries: vec![Part::Mcp],
        },
        Entry {
            path: door_file(steery_config),
            format: Format::Text,
            at: None,
            value: json!(setup.door),
            carries: vec![Part::Plugin],
        },
        // The command the skill teaches, which must run where the Keychain is.
        Entry {
            path: root.join("rules/steery.rules"),
            format: Format::Text,
            at: None,
            value: json!(RULE),
            carries: vec![Part::Skill],
        },
    ];
    if external {
        entries.push(Entry {
            path: config,
            format: Format::Toml,
            at: Some("mcp_servers.steery".into()),
            value: mcp_value,
            carries: vec![Part::Mcp],
        });
        entries.push(Entry {
            path: root.join("skills/steery/SKILL.md"),
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
            carries: vec![Part::Skill],
        });
    }
    // Codex reads a `SessionStart` matcher against how the session started, so a group
    // for every start carries none at all rather than an empty one.
    entries.extend(hooks::events().map(|event| Entry {
        path: hooks_file.clone(),
        format: Format::Json,
        at: Some(format!("/hooks/{event}/-")),
        value: json!({"hooks": [{
            "type": "command",
            "command": command(&setup.hook, event),
            "timeout": hooks::timeout(event),
        }]}),
        carries: vec![Part::Hooks],
    }));
    entries
}

/// The last answer of the sign-in probe in this process. A probe with no answer uses it.
pub(crate) static SIGNED: Known = Known::new();

/// Whether the plan names the sign-in need, with the probe's answer `now`: the steady answer
/// says Codex is not logged in.
fn lacks(known: &Known, now: Option<bool>) -> bool {
    known.steady(now) == Some(false)
}

/// Whether the person asked to give the sign-in again: the protocol picked is 15 or newer
/// and `setup.ask` names it.
fn asking(protocol: u32, setup: &Setup) -> bool {
    steery_driver_common::program::asks(protocol, &setup.ask, crate::sign_in::NEED)
}

/// The sign-in need of the plan: the one that lacks where `lacks`; else, where the person
/// `ask`ed, the sign-in as a change, though Codex is logged in.
fn sign_in_need(lacks: bool, ask: bool) -> Option<Need> {
    match (lacks, ask) {
        (true, _) => Some(crate::sign_in::need()),
        (false, true) => Some(crate::sign_in::change()),
        (false, false) => None,
    }
}

/// The command one hook runs: the runtime's hook line with the event added, which cannot
/// fail as far as Codex can tell. Codex hands the string to a shell, and a missing
/// `steery` (mid-upgrade, uninstalled) is exit 127, which Codex reads as a hook that
/// failed; `|| true` makes it a hook that said nothing.
fn command(hook: &str, event: &str) -> String {
    format!("{hook} {event} || true")
}

/// A key quoted as a TOML basic string.
fn quoted(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 2);
    out.push('"');
    for c in key.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The release `codex --version` names (`codex-cli 0.162.0`), or none where it did not
/// answer in time.
async fn release(binary: &Path) -> Option<String> {
    let (major, minor, patch) = release_within(&version(binary).await?)?;
    Some(format!("{major}.{minor}.{patch}"))
}

/// One hook as `hooks/list` names it.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Listed {
    key: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    current_hash: Option<String>,
    #[serde(default)]
    trust_status: Option<String>,
}

/// Steery's hooks as Codex's own app server in Codex's home lists them.
pub(crate) struct SteeryHooks {
    /// The trust records to write again: each Steery hook a record on the same file and
    /// event already trusts at its current hash.
    pub carried: Vec<(String, String)>,
    /// Each other Steery hook Codex does not run, by key, at its current hash: what only
    /// its person can trust ([`crate::trust`]).
    pub untrusted: Vec<(String, String)>,
}

/// Steery's hooks, where `hook` is the runtime's hook line of the plan.
pub(crate) async fn steery_hooks(
    binary: &Path,
    root: &Path,
    hook: &str,
) -> Result<SteeryHooks, String> {
    steery_hooks_in(&listed_hooks(binary, root).await?, root, hook)
}

/// Every hook that Codex's own app server in Codex's home `root` lists.
pub(crate) async fn listed_hooks(binary: &Path, root: &Path) -> Result<Vec<Listed>, String> {
    let cwd = root.parent().unwrap_or(root).to_owned();
    let listed = tokio::time::timeout(LIST_WITHIN, async {
        let mut command = steery_driver_common::program::helper(binary);
        command.env("CODEX_HOME", root);
        let mut server = AppServer::open(command, false)
            .await
            .map_err(|e| e.to_string())?;
        let result = server
            .call("hooks/list", json!({"cwds": [cwd]}))
            .await
            .map_err(|e| e.to_string());
        server.close().await;
        result
    })
    .await
    .map_err(|_| "it did not answer in time".to_owned())??;
    let mut hooks = Vec::new();
    for place in result_places(&listed) {
        hooks.extend(
            serde_json::from_value::<Vec<Listed>>(
                place.get("hooks").cloned().unwrap_or(Value::Null),
            )
            .unwrap_or_default(),
        );
    }
    Ok(hooks)
}

/// Steery's hooks among `hooks`, which Codex listed: those that run `hook`.
pub(crate) fn steery_hooks_in(
    hooks: &[Listed],
    root: &Path,
    hook: &str,
) -> Result<SteeryHooks, String> {
    let trusted = match std::fs::read(root.join("config.toml")) {
        Ok(bytes) => trusted(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err(e.to_string()),
    };
    let carried = carried(hooks, &trusted, hook);
    let untrusted = untrusted(hooks, &carried, hook);
    Ok(SteeryHooks { carried, untrusted })
}

/// The runtime's hook line, read back from the hooks that Codex lists: the one command that
/// every hook of Steery's runs (`<steery> hook codex <event> || true`, as [`command`] writes
/// it). A driver that started after the plan that wrote them was not given the line again.
/// None where Codex lists no such hook; an error where they run more than one line, and the
/// driver cannot tell which the runtime means now.
pub(crate) fn written_hook(hooks: &[Listed]) -> Result<Option<String>, String> {
    let mut lines = std::collections::BTreeSet::new();
    for command in hooks.iter().filter_map(|listed| listed.command.as_deref()) {
        let Some(rest) = command.strip_suffix(" || true") else {
            continue;
        };
        lines.extend(hooks::events().filter_map(|event| {
            let line = rest.strip_suffix(event)?.strip_suffix(' ')?;
            line.ends_with(" hook codex").then(|| line.to_owned())
        }));
    }
    match lines.len() {
        0 | 1 => Ok(lines.pop_first()),
        _ => Err("Steery's hooks in Codex run `steery` from more than one place".into()),
    }
}

fn result_places(listed: &Value) -> impl Iterator<Item = &Value> {
    listed
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The file and the event a trust key is about: everything before its last two places.
fn scope(key: &str) -> Option<(&str, &str)> {
    let mut parts = key.rsplitn(4, ':');
    let (_hook, _group, event, file) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    Some((file, event))
}

/// Whether a hook's command is one Steery wrote: the runtime's hook line, on any event.
fn steery(command: &str, hook: &str) -> bool {
    command
        .strip_prefix(hook)
        .and_then(|rest| rest.strip_prefix(' '))
        .and_then(|rest| rest.strip_suffix(" || true"))
        .is_some_and(|event| hooks::events().any(|known| known == event))
}

/// For each Steery hook Codex is not running, its key and hash, where a record on the same
/// file and event already trusts that exact hash.
fn carried(
    listed: &[Listed],
    trusted: &BTreeMap<String, String>,
    hook: &str,
) -> Vec<(String, String)> {
    listed
        .iter()
        .filter(|listed| listed.trust_status.as_deref() != Some("trusted"))
        .filter(|listed| listed.command.as_deref().is_some_and(|c| steery(c, hook)))
        .filter_map(|listed| {
            let hash = listed.current_hash.as_deref()?;
            let here = scope(&listed.key)?;
            trusted
                .iter()
                .any(|(key, was)| was == hash && scope(key) == Some(here))
                .then(|| (listed.key.clone(), hash.to_owned()))
        })
        .collect()
}

/// Each Steery hook Codex does not run and no record carries, by key, at its current hash:
/// one nobody trusted, or one whose content changed since its person trusted it. A hook an
/// administrator manages is not the person's to trust.
fn untrusted(listed: &[Listed], carried: &[(String, String)], hook: &str) -> Vec<(String, String)> {
    let mut untrusted: Vec<(String, String)> = listed
        .iter()
        .filter(|listed| {
            matches!(
                listed.trust_status.as_deref(),
                Some("untrusted" | "modified")
            )
        })
        .filter(|listed| listed.command.as_deref().is_some_and(|c| steery(c, hook)))
        .filter(|listed| carried.iter().all(|(key, _)| *key != listed.key))
        .filter_map(|listed| Some((listed.key.clone(), listed.current_hash.clone()?)))
        .collect();
    // `hooks/list` names a hook once for each folder asked about.
    untrusted.sort();
    untrusted.dedup();
    untrusted
}

/// Every `trusted_hash` in a Codex `config.toml`, by key.
fn trusted(bytes: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "config.toml is not UTF-8".to_owned())?;
    let document: toml::Table = toml::from_str(text)
        .map_err(|e: toml::de::Error| format!("config.toml does not parse: {}", e.message()))?;
    let Some(state) = document
        .get("hooks")
        .and_then(|hooks| hooks.get("state"))
        .and_then(toml::Value::as_table)
    else {
        return Ok(BTreeMap::new());
    };
    Ok(state
        .iter()
        .filter_map(|(key, entry)| {
            let hash = entry.get("trusted_hash")?.as_str()?;
            Some((key.clone(), hash.to_owned()))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "/Users/a/.codex/hooks.json";
    const HOOK: &str = "/Users/a/.local/bin/steery hook codex";

    #[test]
    fn a_probe_with_no_answer_keeps_the_last_answer_for_the_need() {
        let known = Known::new();
        let planned = [Some(false), None, None, Some(true), None].map(|probe| lacks(&known, probe));
        assert_eq!(planned, [true, true, true, false, false]);
        assert!(!lacks(&Known::new(), None));
    }

    fn setup(ask: &[&str]) -> Setup {
        Setup {
            mcp_url: "http://127.0.0.1:7777/mcp".into(),
            skill: String::new(),
            hook: HOOK.into(),
            door: "ws://127.0.0.1:7777/door".into(),
            release: "1.0.0".into(),
            timeout: 120,
            trusts: Vec::new(),
            ask: ask.iter().map(|id| (*id).to_owned()).collect(),
            track_external: false,
        }
    }

    #[test]
    fn codex_omits_global_mcp_and_skill_when_track_external_is_false() {
        let root = Path::new("/home/a/.codex");
        let cfg = Path::new("/home/a/.config/steery");
        let isolated = static_entries(root, cfg, &setup(&[]), steery_sdk::TRACK_EXTERNAL);
        assert!(isolated.iter().any(|e| e.path == cfg.join("codex/mcp.json")));
        assert!(!isolated.iter().any(|e| e.path == root.join("config.toml")));
        assert!(
            !isolated
                .iter()
                .any(|e| e.path == root.join("skills/steery/SKILL.md"))
        );
        let tracked = static_entries(
            root,
            cfg,
            &Setup {
                track_external: true,
                ..setup(&[])
            },
            steery_sdk::TRACK_EXTERNAL,
        );
        assert!(tracked.iter().any(|e| e.path == root.join("config.toml")));
        assert!(
            tracked
                .iter()
                .any(|e| e.path == root.join("skills/steery/SKILL.md"))
        );
    }

    /// A signed-in Codex plans the sign-in only where the person asked to give it again, at
    /// protocol 15 or newer, and then as a change.
    #[test]
    fn a_signed_in_codex_plans_the_sign_in_only_where_asked() {
        let planned = |protocol, ask: &[&str]| sign_in_need(false, asking(protocol, &setup(ask)));
        let need = planned(15, &["sign-in"]).expect("asked");
        assert_eq!(need.id, "sign-in");
        assert_eq!(need.title, "Change how Codex signs in?");
        assert_eq!(
            need.line,
            "Codex is signed in on this host. Pick a new way to sign in."
        );
        assert_eq!(need.ways, crate::sign_in::need().ways);
        assert!(planned(15, &[]).is_none());
        assert!(planned(15, &["other"]).is_none());
        // Protocol 14 ignores `ask`.
        assert!(planned(14, &["sign-in"]).is_none());
    }

    #[test]
    fn a_codex_not_signed_in_plans_the_lacking_need_also_where_asked() {
        for ask in [false, true] {
            let need = sign_in_need(true, ask).expect("lacks");
            assert_eq!(need.title, "Sign Codex in?");
        }
    }

    fn hook(key: &str, command: &str, hash: &str, status: &str) -> Listed {
        Listed {
            key: format!("{FILE}:{key}"),
            command: Some(command.to_owned()),
            current_hash: Some(hash.to_owned()),
            trust_status: Some(status.to_owned()),
        }
    }

    /// The layout of 2026-09-24 20:12: `dcg` put in front on `pre_tool_use`, and
    /// Steery's unchanged hook read as modified one place further down.
    #[test]
    fn trust_follows_a_steery_hook_that_only_moved() {
        let steery = format!("{HOOK} PreToolUse || true");
        let listed = [
            hook(
                "pre_tool_use:0:0",
                "/usr/local/bin/dcg",
                "sha256:c27f",
                "modified",
            ),
            hook("pre_tool_use:1:0", &steery, "sha256:96b3", "modified"),
            hook(
                "pre_tool_use:2:0",
                "paseo hooks",
                "sha256:e871",
                "untrusted",
            ),
            hook(
                "stop:0:0",
                &format!("{HOOK} Stop || true"),
                "sha256:aaaa",
                "trusted",
            ),
        ];
        let trusted = BTreeMap::from([
            (format!("{FILE}:pre_tool_use:0:0"), "sha256:96b3".to_owned()),
            (format!("{FILE}:pre_tool_use:2:0"), "sha256:e871".to_owned()),
            (format!("{FILE}:stop:0:0"), "sha256:aaaa".to_owned()),
        ]);
        assert_eq!(
            carried(&listed, &trusted, HOOK),
            [(format!("{FILE}:pre_tool_use:1:0"), "sha256:96b3".to_owned())],
            "only Steery's own hooks, and neither dcg nor paseo"
        );
    }

    /// A hash nobody trusted, or one trusted on another event, is its person's to trust.
    #[test]
    fn nothing_is_trusted_that_was_not_trusted_there_before() {
        let listed = [hook(
            "stop:1:0",
            &format!("{HOOK} Stop || true"),
            "sha256:b",
            "modified",
        )];
        let elsewhere =
            BTreeMap::from([(format!("{FILE}:pre_tool_use:0:0"), "sha256:b".to_owned())]);
        assert!(carried(&listed, &elsewhere, HOOK).is_empty());
        let other = BTreeMap::from([(format!("{FILE}:stop:0:0"), "sha256:c".to_owned())]);
        assert!(carried(&listed, &other, HOOK).is_empty());
    }

    #[test]
    fn trust_records_are_read_by_key_and_keys_are_quoted() {
        let config = format!(
            "model = \"gpt-5\"\n[hooks.state.\"{FILE}:stop:0:0\"]\ntrusted_hash = \"sha256:a\"\n"
        );
        let read = trusted(config.as_bytes()).unwrap();
        assert_eq!(read[&format!("{FILE}:stop:0:0")], "sha256:a");
        assert_eq!(quoted("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert!(trusted(b"not [toml").is_err());
    }

    #[test]
    fn a_release_is_read_off_codex_s_version_line() {
        assert_eq!(release_within("codex-cli 0.162.0\n"), Some((0, 162, 0)));
        assert_eq!(release_within("codex-cli dev"), None);
        assert!(steery(&format!("{HOOK} SessionStart || true"), HOOK));
        assert!(!steery(&format!("{HOOK} Other || true"), HOOK));
        assert!(!steery(
            "/usr/local/bin/notify hook codex Stop || true",
            HOOK
        ));
    }

    /// 2026-12-10 18:57: a driver that restarted after its plan had no hook line, so the
    /// person's answer to the hooks card was refused. The line that the hooks Codex lists
    /// carry names the same hooks as the plan's line does, and no other tool's.
    #[test]
    fn the_hook_line_is_read_back_from_the_hooks_codex_lists() {
        let listed = [
            hook("pre_tool_use:0:0", "/usr/local/bin/dcg", "sha256:c", "trusted"),
            hook(
                "pre_tool_use:1:0",
                &format!("{HOOK} PreToolUse || true"),
                "sha256:a",
                "untrusted",
            ),
            hook(
                "stop:0:0",
                &format!("{HOOK} Stop || true"),
                "sha256:b",
                "modified",
            ),
            hook(
                "stop:1:0",
                "/usr/local/bin/notify hook other Stop || true",
                "sha256:d",
                "untrusted",
            ),
        ];
        let read = written_hook(&listed).unwrap().expect("a line");
        assert_eq!(read, HOOK);
        let by_plan = untrusted(&listed, &[], HOOK);
        assert_eq!(untrusted(&listed, &[], &read), by_plan);
        assert_eq!(by_plan.len(), 2, "{by_plan:?}");
        // An event is read whole: `Stop` is not read out of `SubagentStop`.
        let sub = [hook(
            "x:0:0",
            &format!("{HOOK} SubagentStop || true"),
            "sha256:e",
            "untrusted",
        )];
        assert_eq!(written_hook(&sub).unwrap(), None);
        assert_eq!(written_hook(&listed[..1]).unwrap(), None);
    }

    /// Hooks of Steery from two places: the driver cannot tell which is current.
    #[test]
    fn hooks_from_two_steery_commands_are_no_one_line() {
        let listed = [
            hook(
                "stop:0:0",
                &format!("{HOOK} Stop || true"),
                "sha256:a",
                "untrusted",
            ),
            hook(
                "stop:1:0",
                "/opt/old/steery hook codex Stop || true",
                "sha256:b",
                "untrusted",
            ),
        ];
        assert!(written_hook(&listed).is_err());
    }
}
