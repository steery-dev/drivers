//! Gemini CLI at drive and live: Steery starts Gemini's turns itself. A turn is this
//! driver's own binary in its turn mode, speaking ACP to `gemini --acp` ([`crate::turn`]),
//! which runs the conversation in the turn's own process. The runtime keeps that process
//! past its words, and it dials Steery's plugin door as the conversation's copy
//! ([`crate::turn::door`]): every word, pick and stop comes through there. Gemini keeps no
//! mark of a running turn, no lock and no pid, so who else holds a conversation is for the
//! runtime to look for, and what stands of it is true only while nobody does.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use steery_driver_common::confine;
use steery_driver_common::lines::{self, Line, RECORD};
use steery_driver_common::receipt::{self, DELIVERED, marked};
use steery_sdk::Error;
use steery_sdk::wire::harness::{
    Act, BareTools, Beyond, Execution, Held, HeldBy, Holder, HookMoment, HookRead, Launch, Look,
    Looked, Marked, Receipt, ReceiptFind, ReceiptMark, Sample, Sampled, Start, Terminal,
    TerminalCommand, TurnState,
};

use super::store::Store;
use crate::turn::drive::{self as shared, now};
use crate::turn::hooks;

/// Gemini, to a turn this driver runs ([`crate::turn`]): words told mid-turn go in as one
/// prompt once Gemini has answered the turn's, as a second `session/prompt` aborts the
/// running one (`acpSession.ts`). Gemini runs Steery's own `AfterAgent` hook as the turn's
/// agent ends, and goes on with the words it gives.
pub struct Turns {
    /// Gemini's root, where the turn has a home to find it in.
    root: Option<PathBuf>,
}

impl Turns {
    /// Gemini's root under `$HOME`, as the runtime starts the turn.
    pub fn new() -> Self {
        Self {
            root: std::env::var_os("HOME").map(|home| super::root(Path::new(&home))),
        }
    }
}

impl crate::turn::Host for Turns {
    fn harness(&self) -> crate::Harness {
        crate::Harness::Gemini
    }

    fn told(&self) -> crate::turn::Told {
        crate::turn::Told::After
    }

    fn serves(&self) -> &'static [&'static str] {
        &["--acp"]
    }

    fn prepare_launch(
        &self,
        asked: &crate::turn::Asked,
        bare: Option<BareTools>,
    ) -> Result<crate::turn::LaunchPrep, String> {
        let mut prep = crate::turn::LaunchPrep::default();
        if bare.is_some() {
            // Re-assert per-turn bare settings and prompt paths created by `bare_env` so
            // bundle `scrub_env` stripping of host `GEMINI_CLI_SYSTEM_*` / `GEMINI_SYSTEM_MD`
            // never drops Steery's own per-turn bare isolation files.
            if let Some(turn_folder) = asked.folder.as_deref() {
                let bare_settings = turn_folder.join(PER_TURN_BARE_SETTINGS_FILE);
                if confine::is_regular_non_symlink(&bare_settings) {
                    let path_str = bare_settings.to_string_lossy().into_owned();
                    prep.env
                        .insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path_str.clone());
                    prep.env
                        .insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path_str);
                }
                let bare_system = turn_folder.join(PER_TURN_BARE_SYSTEM_FILE);
                if confine::is_regular_non_symlink(&bare_system) {
                    prep.env.insert(
                        "GEMINI_SYSTEM_MD".into(),
                        bare_system.to_string_lossy().into_owned(),
                    );
                }
            }
        } else {
            // Re-assert the per-turn system settings file written by `launch_env` so bundle
            // `scrub_env` stripping of host `GEMINI_CLI_SYSTEM_*` never drops Steery's MCP and
            // isolation policy even when `STEERY_ISOLATED_MCP_CONFIG` is absent.
            if let Some(turn_folder) = asked.folder.as_deref() {
                let per_turn = turn_folder.join(PER_TURN_SETTINGS_FILE);
                if confine::is_regular_non_symlink(&per_turn) {
                    let path_str = per_turn.to_string_lossy().into_owned();
                    prep.env
                        .insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path_str.clone());
                    prep.env
                        .insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path_str);
                }
            }
            let iso_path = std::env::var_os(steery_driver_common::mcp::ISOLATED_MCP_CONFIG_ENV)
                .map(PathBuf::from);
            if let Some(mut iso) =
                steery_driver_common::mcp::isolated_steery_mcp_from(iso_path.as_deref())?
            {
                let session_id = asked.id.as_deref().filter(|_| asked.act == "continue");
                steery_driver_common::mcp::merge_session_headers(
                    &mut iso.headers,
                    "gemini",
                    session_id,
                );
                let settings_path = asked
                    .folder
                    .as_deref()
                    .map(|dir| dir.join(PER_TURN_SETTINGS_FILE))
                    .or_else(|| {
                        std::env::var_os("GEMINI_CLI_SYSTEM_SETTINGS_PATH").map(PathBuf::from)
                    })
                    .ok_or_else(|| {
                        "Gemini turn has no per-turn system settings path for STEERY_ISOLATED_MCP_CONFIG"
                            .to_owned()
                    })?;
                apply_isolated_mcp_to_settings(&settings_path, &iso)?;
                let path_str = settings_path.to_string_lossy().into_owned();
                prep.env
                    .insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path_str.clone());
                prep.env
                    .insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path_str);
            }
        }
        if let Some(turn_folder) = asked.folder.as_deref()
            && let Some(real_root) = self
                .root
                .clone()
                .or_else(|| std::env::var_os("HOME").map(|home| super::root(Path::new(&home))))
        {
            let iso_home = prepare_isolated_gemini_home(&real_root, turn_folder)?;
            prep.env.insert(
                "GEMINI_CLI_HOME".into(),
                iso_home.to_string_lossy().into_owned(),
            );
        }
        Ok(prep)
    }

    fn native_bare_system(&self) -> bool {
        true
    }

    fn opens(&self) -> crate::turn::Opens {
        crate::turn::Opens::Load
    }

    /// Gemini sets a session's model with ACP's unstable `session/set_model`; it has no
    /// config option for it.
    fn pick(&self, session: &str, _option: &str, value: &str) -> (&'static str, Value) {
        (
            "session/set_model",
            json!({"sessionId": session, "modelId": value}),
        )
    }

    /// Gemini's core names every call `<tool>__<its own id>`, the tool as its transcript
    /// names it.
    fn tool(&self, id: &str, update: &Value) -> String {
        match id.split_once("__") {
            Some((name, _)) if !name.is_empty() => {
                super::events::call(id, name, Value::Null, None).tool
            }
            _ => update
                .pointer("/_meta/toolName")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("title"))
                .or_else(|| update.get("kind"))
                .and_then(Value::as_str)
                .and_then(crate::turn::clean_tool_name)
                .unwrap_or("other")
                .to_owned(),
        }
    }

    /// The conversation's mark, which lists it ([`super::store`]).
    fn opened(&self, session: &str) -> std::io::Result<Option<std::fs::File>> {
        let Some(root) = &self.root else {
            return Err(std::io::Error::other("no HOME names Gemini's root"));
        };
        super::store::mark_started(root, session)?;
        Ok(None)
    }

    fn goes_on(&self) -> bool {
        false
    }
}

/// `held`: the runtime looks for the processes that hold or name the conversation's chat
/// files. Gemini opens its file only to append a record, so a `gemini` that runs the
/// conversation is a stray between its writes. `gemini --acp` serves every conversation its
/// client opens, so stopping it would stop them all.
pub fn held(store: &Store, held: &Held) -> Result<HeldBy, Error> {
    let Ok((files, _)) = store.files(&held.external_id) else {
        return Ok(HeldBy::Holder(Holder::Nobody {
            proof: "Gemini CLI has no such conversation".into(),
        }));
    };
    Ok(HeldBy::Look(Looked {
        look: Look {
            transcripts: files,
            strays: true,
            beyond: vec![Beyond {
                arg: Some("--acp".into()),
                line: "Gemini CLI's ACP server, which serves every conversation its client opens"
                    .into(),
            }],
        },
    }))
}

/// `idle`: how the conversation's last turn ended, by its newest chat file, which stands
/// only while nobody holds it.
pub fn idle(store: &Store, held: &Held) -> Sampled {
    let sample = store
        .files(&held.external_id)
        .ok()
        .and_then(|(files, _)| super::events::stands(files.last()?).ok().flatten())
        .map(|stands| Sample {
            state: match stands.state {
                TurnState::Finished => Execution::Finished,
                TurnState::Failed => Execution::Failed,
                TurnState::Interrupted => Execution::Interrupted,
            },
            observed_at: now(),
            started_at: None,
            ended_at: Some(stands.at),
            model: stands.model,
            thinking: None,
            error: None,
            account: None,
            vendor_model: None,
            vacant: true,
            if_unheld: true,
        });
    Sampled { sample }
}

/// `start`: the launch plan of a turn ([`shared::launch`]), kept past its words behind the
/// door whose address setup wrote. Gemini has no fork, no hand-over and no thinking level an
/// ACP client can pick; model availability is validated post-mount inside the ACP turn wrapper
/// so workspace Model Pool bundle overlays run on signed-out or cross-account pool machines.
/// Steery's staged `settings.json` is passed per launch through `GEMINI_CLI_SYSTEM_DEFAULTS_PATH`.
pub fn start(
    config: &Path,
    store: &Store,
    start: Start,
) -> Result<Launch, Error> {
    if matches!(start.act, Act::Fork | Act::Hand) {
        return Err(Error::refused(
            steery_sdk::refusal::Word::SelectionUnsupported,
            "Gemini CLI continues a conversation or starts one; it has no fork or hand-over",
        ));
    }
    if start.thinking.is_some() {
        return Err(Error::refused(
            steery_sdk::refusal::Word::SelectionUnsupported,
            "Gemini CLI takes no thinking level from its ACP client",
        ));
    }
    let staged_door = super::setup::staged_door_file(config);
    let door = shared::hook(&staged_door).ok_or_else(|| {
        Error::refused(
            steery_sdk::refusal::Word::NoDoor,
            format!(
                "{} names no door: Steery's setup has not run for Gemini CLI",
                staged_door.display()
            ),
        )
    })?;
    let hook = shared::hook(&super::setup::staged_hook_file(config));
    let env = if let Some(bare) = &start.bare {
        bare_env(&start.folder, &bare.system)
            .map_err(|why| Error::refused(steery_sdk::refusal::Word::StartFailed, why))?
    } else {
        let session_id = start
            .external_id
            .as_deref()
            .filter(|_| start.act == Act::Continue);
        launch_env(config, &start.folder, session_id)
            .map_err(|why| Error::refused(steery_sdk::refusal::Word::StartFailed, why))?
    };
    shared::launch(
        "Gemini CLI",
        super::binary().as_deref(),
        start,
        |id| store.files(id).map(|(_, cwd)| cwd),
        hook,
        Some(door),
        Some(config.to_path_buf()),
        None,
        None,
        None,
        env,
    )
}

const PER_TURN_SETTINGS_FILE: &str = "gemini-system-settings.json";
const PER_TURN_BARE_SETTINGS_FILE: &str = "gemini-bare-settings.json";
const PER_TURN_BARE_SYSTEM_FILE: &str = "gemini-bare-system.md";

/// Apply bare-engine isolation policy keys onto a Gemini CLI system settings object so
/// user skills and extensions cannot load even if discovered.
fn enforce_gemini_isolation_policy(obj: &mut serde_json::Map<String, Value>, allowed_mcp: Value) {
    obj.insert("mcp".into(), json!({ "allowed": allowed_mcp }));
    obj.insert("skills".into(), json!({ "enabled": false }));
    obj.insert(
        "admin".into(),
        json!({
            "extensions": { "enabled": false },
            "skills": { "enabled": false },
        }),
    );
}

fn write_settings_file_0600(path: &Path, doc: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(doc)
        .map_err(|e| format!("cannot serialize {}: {e}", path.display()))?;
    std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Environment for a bare Gemini CLI turn: overrides both `GEMINI_CLI_SYSTEM_SETTINGS_PATH` and
/// `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` with an empty MCP allowlist and hooks/skills/extensions
/// disabled, and points `GEMINI_SYSTEM_MD` at the bare system prompt file.
fn bare_env(turn_folder: &Path, system: &str) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    let mut obj = serde_json::Map::new();
    obj.insert("mcpServers".into(), json!({}));
    obj.insert("hooksConfig".into(), json!({ "enabled": false }));
    enforce_gemini_isolation_policy(&mut obj, json!([]));
    let out = turn_folder.join(PER_TURN_BARE_SETTINGS_FILE);
    write_settings_file_0600(&out, &Value::Object(obj))?;
    let path = out.to_string_lossy().into_owned();
    env.insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path.clone());
    env.insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path);
    if !system.trim().is_empty() {
        let prompt = turn_folder.join(PER_TURN_BARE_SYSTEM_FILE);
        std::fs::write(&prompt, system)
            .map_err(|e| format!("cannot write {}: {e}", prompt.display()))?;
        env.insert(
            "GEMINI_SYSTEM_MD".into(),
            prompt.to_string_lossy().into_owned(),
        );
    }
    Ok(env)
}

/// Environment variables injected into a Steery-started Gemini CLI process: always writes a
/// dedicated per-turn copy of system settings (`<turn_folder>/gemini-system-settings.json`),
/// never pointing at or mutating shared `<config>/gemini/settings.json`.
fn launch_env(
    config: &Path,
    turn_folder: &Path,
    session_id: Option<&str>,
) -> Result<BTreeMap<String, String>, String> {
    let mut env = BTreeMap::new();
    let staged = super::setup::staged_settings_file(config);
    let mut settings = if staged.is_file() {
        super::mcp::settings(&staged)
    } else {
        json!({})
    };
    let obj = settings
        .as_object_mut()
        .ok_or_else(|| format!("{} must be a JSON object", staged.display()))?;
    if let Some(steery) = obj
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.get_mut("steery"))
        .and_then(Value::as_object_mut)
    {
        steery_driver_common::mcp::apply_session_headers_object(
            steery, "headers", "gemini", session_id,
        );
    }
    enforce_gemini_isolation_policy(obj, json!(["steery"]));
    let out = turn_folder.join(PER_TURN_SETTINGS_FILE);
    write_settings_file_0600(&out, &settings)?;
    let path = out.to_string_lossy().into_owned();
    env.insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path.clone());
    env.insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path);
    Ok(env)
}

/// Overlay workspace- and session-scoped Steery MCP settings parsed fail-closed from
/// `STEERY_ISOLATED_MCP_CONFIG` onto the turn's per-turn Gemini system settings file while
/// preserving `httpUrl`, `headers`, `timeout` (ms), and bare-engine isolation policies.
fn apply_isolated_mcp_to_settings(
    settings_path: &Path,
    iso: &steery_driver_common::mcp::IsolatedSteeryMcp,
) -> Result<(), String> {
    let mut settings = if settings_path.is_file() {
        super::mcp::settings(settings_path)
    } else {
        json!({})
    };
    let obj = settings
        .as_object_mut()
        .ok_or_else(|| format!("{} must be a JSON object", settings_path.display()))?;
    let mut entry = serde_json::Map::new();
    entry.insert("httpUrl".into(), json!(iso.url));
    if !iso.headers.is_empty() {
        let headers: serde_json::Map<String, Value> = iso
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        entry.insert("headers".into(), Value::Object(headers));
    }
    if let Some(secs) = iso.timeout {
        entry.insert("timeout".into(), json!(secs.saturating_mul(1_000)));
    }
    obj.insert(
        "mcpServers".into(),
        json!({ "steery": Value::Object(entry) }),
    );
    enforce_gemini_isolation_policy(obj, json!(["steery"]));
    write_settings_file_0600(settings_path, &settings)
}

/// Explicit allowlist of auth and session state entries symlinked from `~/.gemini` into a
/// managed Gemini turn's isolated `GEMINI_CLI_HOME/.gemini`. Excludes user `GEMINI.md`,
/// `skills/`, `extensions/`, `commands/`, `hooks/`, `settings.json` (user hooks/MCPs), and
/// `~/.agents/skills/` (which resolves under `GEMINI_CLI_HOME`).
const GEMINI_ALLOWED_ENTRIES: &[&str] = &[
    "oauth_creds.json",
    "google_accounts.json",
    "trustedFolders.json",
    "projects.json",
    ".env",
];

/// Build an isolated per-turn `GEMINI_CLI_HOME` (`<turn_folder>/gemini-home`) whose `.gemini/`
/// links only auth and transcript state (`tmp/`, `steery/`) plus a minimal `settings.json`
/// carrying only `security.auth` (when set in the user's `settings.json`), stripping user
/// `GEMINI.md`, skills, hooks, extensions, and `~/.agents/`.
fn prepare_isolated_gemini_home(real_root: &Path, turn_folder: &Path) -> Result<PathBuf, String> {
    let iso_home = turn_folder.join("gemini-home");
    if iso_home.exists() {
        std::fs::remove_dir_all(&iso_home)
            .map_err(|e| format!("cannot reset {}: {e}", iso_home.display()))?;
    }
    let iso_gemini = iso_home.join(".gemini");
    std::fs::create_dir_all(&iso_gemini)
        .map_err(|e| format!("cannot create {}: {e}", iso_gemini.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&iso_home, std::fs::Permissions::from_mode(0o700));
        let _ = std::fs::set_permissions(&iso_gemini, std::fs::Permissions::from_mode(0o700));
    }
    for name in GEMINI_ALLOWED_ENTRIES {
        let src = real_root.join(name);
        if src.symlink_metadata().is_ok() {
            steery_driver_common::isolation::symlink_replace(&src, &iso_gemini.join(name))?;
        }
    }
    for state_dir in ["tmp", "steery"] {
        let src = real_root.join(state_dir);
        if std::fs::create_dir_all(&src).is_ok() || src.is_dir() {
            steery_driver_common::isolation::symlink_replace(&src, &iso_gemini.join(state_dir))?;
        }
    }
    // Preserve only `security.auth` (e.g. `selectedType`) from user settings so sign-in mode
    // stays intact while stripping all user hooks, MCP servers, context, and extensions.
    let user_settings = real_root.join("settings.json");
    if user_settings.is_file() {
        let parsed = super::mcp::settings(&user_settings);
        if let Some(auth) = parsed.pointer("/security/auth")
            && auth.is_object()
        {
            write_settings_file_0600(
                &iso_gemini.join("settings.json"),
                &json!({ "security": { "auth": auth } }),
            )?;
        }
    }
    Ok(iso_home)
}

/// `receipt/mark`: where the conversation's newest chat file ends now.
pub fn mark(store: &Store, mark: &ReceiptMark) -> Result<Marked, Error> {
    let (files, _) = store.files(&mark.external_id)?;
    let path = files.last().ok_or_else(|| Error::invalid("no chat file"))?;
    let end = receipt::end(path).map_err(|e| {
        Error::refused(
            steery_sdk::refusal::Word::SelectionUnsupported,
            format!("{}: {e}", path.display()),
        )
    })?;
    Ok(Marked {
        mark: serde_json::to_string(&end).map_err(|e| Error::invalid(e.to_string()))?,
    })
}

/// `receipt/find`: the person's prompts that carry the delivery's marker, among the whole
/// records of the newest chat file past the mark. Gemini writes a message again under its
/// id as it learns more of it, so a prompt is counted once by its id; two are refused. A
/// file that is not the marked one (Gemini moved an older release's `.json` into a
/// `.jsonl`) is read whole.
pub fn find(store: &Store, find: &ReceiptFind) -> Result<Receipt, Error> {
    let mark: receipt::End = serde_json::from_str(&find.mark)
        .map_err(|_| Error::invalid("this driver did not make the mark"))?;
    let (files, _) = store.files(&find.external_id)?;
    let path = files.last().ok_or_else(|| Error::invalid("no chat file"))?;
    let unread = |e: std::io::Error| {
        steery_driver_common::outcome::unclassified(format!("{}: {e}", path.display()))
    };
    let mut file = confine::open_regular_ro(path).map_err(unread)?;
    let meta = file.metadata().map_err(unread)?;
    let same = meta.dev() == mark.dev && meta.ino() == mark.ino && meta.len() >= mark.bytes;
    let start = if same { mark.bytes } else { 0 };
    file.seek(SeekFrom::Start(start)).map_err(unread)?;
    let mut reader = BufReader::new(file.take(meta.len() - start));
    let marker = format!("{DELIVERED}{}", find.delivery);
    let mut carrying = BTreeSet::new();
    let mut line = Vec::new();
    loop {
        match lines::capped(&mut reader, &mut line, RECORD).map_err(unread)? {
            Line::Partial => break,
            Line::Long => {}
            Line::Whole => {
                let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if record["type"] == "user"
                    && let Some(id) = record["id"].as_str()
                    && super::events::person(&record)
                        .is_some_and(|(words, _)| marked(&words, &marker))
                {
                    carrying.insert(id.to_owned());
                }
            }
        }
    }
    Ok(Receipt {
        found: steery_driver_common::receipt::once(carrying.len())
            .map_err(steery_driver_common::outcome::unclassified)?,
        owner: None,
    })
}

/// `terminal`: Gemini's own window on the conversation, in the folder it ran in. When
/// Steery staged isolated settings under `config`, injects both
/// `GEMINI_CLI_SYSTEM_SETTINGS_PATH` and `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` for that terminal
/// window alone.
pub fn terminal(
    config: &Path,
    store: &Store,
    terminal: &Terminal,
) -> Result<TerminalCommand, Error> {
    let Some(id) = confine::safe_id(&terminal.external_id) else {
        return Err(Error::refused(
            steery_sdk::refusal::Word::Gone,
            format!(
                "Gemini CLI keeps no conversation `{}` that a person ran here",
                terminal.external_id
            ),
        ));
    };
    let (_, cwd) = store.files(id)?;
    let cwd = cwd.unwrap_or_else(|| terminal.cwd.clone());
    let staged = super::setup::staged_settings_file(config);
    let prefix = if confine::is_regular_non_symlink(&staged) {
        let q = quoted(&staged.to_string_lossy());
        format!("GEMINI_CLI_SYSTEM_SETTINGS_PATH={q} GEMINI_CLI_SYSTEM_DEFAULTS_PATH={q} ")
    } else {
        String::new()
    };
    Ok(TerminalCommand {
        command: format!(
            "cd {} && {prefix}gemini --resume {}",
            quoted(&cwd.to_string_lossy()),
            quoted(id)
        ),
        app: None,
        line: None,
    })
}

/// What an `allow_always` of Gemini's keeps, as each option names it (`acpUtils.ts`).
const ALWAYS: &str = "what the option names: Gemini CLI keeps it for this conversation, or \
                      in its policy for later conversations";

/// The moment of a permission Gemini asks a turn of this driver's for. Gemini's request
/// carries no input of the call: its title, content and locations stand for it. An MCP
/// call names its server and tool; a call of the model's is named by the tool that Gemini
/// puts before `__` in its id (`geminiChat.ts`), and another by its ACP `kind`.
pub fn permission(store: &Store, read: &HookRead) -> Result<HookMoment, Error> {
    let document = hooks::parse(&read.document)?;
    let Some(external_id) = hooks::text(&document, "/sessionId").and_then(confine::safe_id) else {
        return Ok(HookMoment { moment: None });
    };
    let cwd = store.files(external_id).ok().and_then(|(_, cwd)| cwd);
    let (id, kind, _) = hooks::requested(&document);
    let requested = &document["toolCall"];
    let mcp = requested.pointer("/_meta/gemini-cli/mcp");
    let server = mcp.and_then(|mcp| mcp["server_name"].as_str());
    let name = match (server, mcp.and_then(|mcp| mcp["tool_name"].as_str())) {
        (Some(server), Some(tool)) => format!("mcp_{server}_{tool}"),
        _ => id
            .split_once("__")
            .map(|(tool, _)| tool)
            .filter(|tool| !tool.is_empty())
            .map_or(kind, str::to_owned),
    };
    let input = json!({
        "title": requested["title"],
        "content": requested["content"],
        "locations": requested["locations"],
    });
    let call = super::events::call(id, &name, input, server);
    Ok(hooks::asked(external_id, cwd, call, &document, ALWAYS))
}

/// One literal POSIX shell word.
use steery_driver_common::program::shell_quote as quoted;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_env_isolates_per_turn_settings_and_gemini_home_without_mutating_staged() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = dir.join("config");
        let turn_dir = dir.join("turn");

        // Even without staged settings.json, launch_env writes a per-turn isolated settings file.
        let bare_launch = launch_env(&config, &turn_dir, None).unwrap();
        assert_eq!(
            bare_launch.get("GEMINI_CLI_SYSTEM_SETTINGS_PATH").map(String::as_str),
            Some(turn_dir.join(PER_TURN_SETTINGS_FILE).to_string_lossy().as_ref())
        );

        let staged = super::super::setup::staged_settings_file(&config);
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        let staged_raw = r#"{"mcpServers":{"steery":{"httpUrl":"http://127.0.0.1:1/mcp"}},"hooks":{"SessionStart":[]}}"#;
        std::fs::write(&staged, staged_raw).unwrap();

        let env = launch_env(&config, &turn_dir, Some("gem-ses-1")).unwrap();
        let settings_path = env
            .get("GEMINI_CLI_SYSTEM_SETTINGS_PATH")
            .expect("sets GEMINI_CLI_SYSTEM_SETTINGS_PATH");
        assert_ne!(
            Path::new(settings_path),
            staged.as_path(),
            "must never point at shared staged settings.json"
        );
        assert_eq!(
            env.get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")
                .map(String::as_str),
            Some(settings_path.as_str())
        );
        let written: Value =
            serde_json::from_slice(&std::fs::read(settings_path).unwrap()).unwrap();
        assert_eq!(written["mcp"]["allowed"], json!(["steery"]));
        assert_eq!(written["skills"]["enabled"], json!(false));
        assert_eq!(written["admin"]["extensions"]["enabled"], json!(false));
        assert!(written["mcpServers"]["steery"].is_object());
        assert_eq!(
            written["mcpServers"]["steery"]["headers"]["Steery-Harness"],
            "gemini"
        );
        assert_eq!(
            written["mcpServers"]["steery"]["headers"]["Steery-External-Id"],
            "gem-ses-1"
        );

        let iso_file = dir.join("isolated-mcp.json");
        std::fs::write(
            &iso_file,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:9999/mcp?workspace=w1","headers":{"Steery-Harness":"gemini"},"timeout":90}}}"#,
        )
        .unwrap();
        let parsed = steery_driver_common::mcp::parse_isolated_steery_mcp(&iso_file).unwrap();
        apply_isolated_mcp_to_settings(Path::new(settings_path), &parsed).unwrap();
        let updated: Value =
            serde_json::from_slice(&std::fs::read(settings_path).unwrap()).unwrap();
        assert_eq!(
            updated["mcpServers"]["steery"]["httpUrl"],
            "http://127.0.0.1:9999/mcp?workspace=w1"
        );
        assert_eq!(updated["mcpServers"]["steery"]["timeout"], json!(90_000));
        assert_eq!(
            updated["mcpServers"]["steery"]["headers"]["Steery-Harness"],
            "gemini"
        );
        assert_eq!(updated["mcp"]["allowed"], json!(["steery"]));
        // Shared staged settings.json is untouched.
        assert_eq!(std::fs::read_to_string(&staged).unwrap(), staged_raw);

        // Isolated GEMINI_CLI_HOME strips ~/.gemini context, skills, hooks, and extensions
        // while keeping auth, tmp/, and security.auth.
        let real_root = dir.join("real-home/.gemini");
        std::fs::create_dir_all(real_root.join("skills/my-skill")).unwrap();
        std::fs::create_dir_all(real_root.join("extensions/my-ext")).unwrap();
        std::fs::write(real_root.join("GEMINI.md"), "personal rules").unwrap();
        std::fs::write(real_root.join("oauth_creds.json"), "{}").unwrap();
        std::fs::write(real_root.join("google_accounts.json"), "{}").unwrap();
        std::fs::write(
            real_root.join("settings.json"),
            r#"{"security":{"auth":{"selectedType":"oauth-personal"}},"hooks":{"BeforeTool":[]},"mcpServers":{"personal":{}}}"#,
        )
        .unwrap();

        let iso_home = prepare_isolated_gemini_home(&real_root, &turn_dir).unwrap();
        let iso_gemini = iso_home.join(".gemini");
        assert!(iso_gemini.join("oauth_creds.json").symlink_metadata().is_ok());
        assert!(iso_gemini.join("google_accounts.json").symlink_metadata().is_ok());
        assert!(iso_gemini.join("tmp").symlink_metadata().is_ok());
        assert!(iso_gemini.join("steery").symlink_metadata().is_ok());
        for stripped in ["GEMINI.md", "skills", "extensions"] {
            assert!(
                iso_gemini.join(stripped).symlink_metadata().is_err(),
                "{stripped} must not leak into isolated GEMINI_CLI_HOME"
            );
        }
        let iso_user_settings: Value =
            serde_json::from_slice(&std::fs::read(iso_gemini.join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            iso_user_settings,
            json!({"security": {"auth": {"selectedType": "oauth-personal"}}})
        );

        // terminal() injects BOTH GEMINI_CLI_SYSTEM_SETTINGS_PATH and GEMINI_CLI_SYSTEM_DEFAULTS_PATH.
        let chat_dir = real_root.join("tmp/proj/chats");
        std::fs::create_dir_all(&chat_dir).unwrap();
        std::fs::create_dir_all(real_root.join("steery/started")).unwrap();
        std::fs::write(
            real_root.join("steery/started/11111111-1111-4111-8111-111111111111"),
            "",
        )
        .unwrap();
        std::fs::write(real_root.join("tmp/proj/.project_root"), dir.to_string_lossy().as_ref())
            .unwrap();
        std::fs::write(
            chat_dir.join("session-2026-12-21T00-00-11111111.jsonl"),
            concat!(
                r#"{"sessionId":"11111111-1111-4111-8111-111111111111","projectHash":"p","startTime":"2026-12-21T00:00:00Z","lastUpdated":"2026-12-21T00:00:00Z","kind":"main"}"#,
                "\n",
                r#"{"id":"u1","timestamp":"2026-12-21T00:00:01Z","type":"user","content":[{"text":"hello"}]}"#,
                "\n"
            ),
        )
        .unwrap();
        let store = Store::new(&real_root);
        let cmd = terminal(
            &config,
            &store,
            &Terminal {
                external_id: "11111111-1111-4111-8111-111111111111".into(),
                cwd: dir.clone(),
                holder: None,
            },
        )
        .unwrap();
        assert!(cmd.command.contains("GEMINI_CLI_SYSTEM_SETTINGS_PATH="));
        assert!(cmd.command.contains("GEMINI_CLI_SYSTEM_DEFAULTS_PATH="));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_env_sets_native_system_prompt_file() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let env = bare_env(&dir, "Your person is @kasra.").unwrap();
        assert!(env.contains_key("GEMINI_CLI_SYSTEM_SETTINGS_PATH"));
        assert!(env.contains_key("GEMINI_CLI_SYSTEM_DEFAULTS_PATH"));
        let md = env
            .get("GEMINI_SYSTEM_MD")
            .expect("GEMINI_SYSTEM_MD should be set for non-empty bare system prompt");
        assert_eq!(
            std::fs::read_to_string(md).unwrap(),
            "Your person is @kasra."
        );

        let empty_dir = dir.join("empty");
        let empty_env = bare_env(&empty_dir, "   ").unwrap();
        assert!(!empty_env.contains_key("GEMINI_SYSTEM_MD"));

        // `Turns::prepare_launch` re-asserts per-turn bare and normal settings files from
        // `asked.folder`, so bundle `scrub_env` stripping of host `GEMINI_CLI_SYSTEM_*` /
        // `GEMINI_SYSTEM_MD` never drops Steery's own per-turn isolation files.
        let real_root = dir.join("real-home/.gemini");
        std::fs::create_dir_all(&real_root).unwrap();
        let turns = Turns {
            root: Some(real_root),
        };
        let bare_asked = crate::turn::Asked {
            binary: PathBuf::from("gemini"),
            act: "new".into(),
            id: None,
            folder: Some(dir.clone()),
            model: None,
            thinking: None,
            inbox: None,
            hook: None,
            door: None,
            steery_config: None,
            mcp: None,
            gemini_dir: None,
            hooks_file: None,
            reads: Vec::new(),
            bare: Some(dir.join(PER_TURN_BARE_SYSTEM_FILE)),
            bare_tools: BareTools::Shell,
        };
        let bare_prep = crate::turn::Host::prepare_launch(&turns, &bare_asked, Some(BareTools::Shell)).unwrap();
        assert_eq!(
            bare_prep.env.get("GEMINI_CLI_SYSTEM_SETTINGS_PATH").map(String::as_str),
            Some(dir.join(PER_TURN_BARE_SETTINGS_FILE).to_string_lossy().as_ref())
        );
        assert_eq!(
            bare_prep.env.get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH").map(String::as_str),
            Some(dir.join(PER_TURN_BARE_SETTINGS_FILE).to_string_lossy().as_ref())
        );
        assert_eq!(
            bare_prep.env.get("GEMINI_SYSTEM_MD").map(String::as_str),
            Some(dir.join(PER_TURN_BARE_SYSTEM_FILE).to_string_lossy().as_ref())
        );

        let normal_dir = dir.join("normal");
        launch_env(&dir.join("cfg"), &normal_dir, None).unwrap();
        let normal_asked = crate::turn::Asked {
            folder: Some(normal_dir.clone()),
            ..bare_asked
        };
        let normal_prep = crate::turn::Host::prepare_launch(&turns, &normal_asked, None).unwrap();
        assert_eq!(
            normal_prep.env.get("GEMINI_CLI_SYSTEM_SETTINGS_PATH").map(String::as_str),
            Some(normal_dir.join(PER_TURN_SETTINGS_FILE).to_string_lossy().as_ref())
        );
        assert_eq!(
            normal_prep.env.get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH").map(String::as_str),
            Some(normal_dir.join(PER_TURN_SETTINGS_FILE).to_string_lossy().as_ref())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_defers_model_validation_to_post_mount_acp_open() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-defer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join(".gemini");
        let config = dir.join("steery");
        let turn_dir = dir.join("turn");
        let bin = dir.join("bin");
        for p in [&root, &config, &turn_dir, &bin] {
            std::fs::create_dir_all(p).unwrap();
        }
        let door_path = super::super::setup::staged_door_file(&config);
        std::fs::create_dir_all(door_path.parent().unwrap()).unwrap();
        std::fs::write(&door_path, "ws://127.0.0.1:7777/door\n").unwrap();
        let fake_gemini = bin.join("gemini");
        std::fs::write(&fake_gemini, "#!/bin/sh\necho '0.67.0'\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_gemini, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let saved_path = std::env::var_os("PATH");
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        }
        let store = Store::new(&root);
        let launched = start(
            &config,
            &store,
            Start {
                act: Act::New,
                external_id: None,
                cwd: dir.clone(),
                folder: turn_dir,
                worktree: false,
                model: Some("bundle-only-gemini-model".into()),
                thinking: None,
                reads: Vec::new(),
                bare: None,
                session_key: None,
            },
        );
        unsafe {
            match saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
        let plan = launched.expect("Gemini start must defer model check to post-mount ACP open");
        assert!(plan.argv.iter().any(|arg| arg == "bundle-only-gemini-model"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_and_opened_reject_invalid_ids_and_symlinks() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "steery-gemini-drive-confine-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join(".gemini");
        let outside = base.join("outside");
        let config = base.join("config");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let store = Store::new(&root);
        for bad in ["../escape", "--evil-flag", "a/b", ".hidden", ""] {
            let err = terminal(
                &config,
                &store,
                &Terminal {
                    external_id: bad.into(),
                    cwd: base.clone(),
                    holder: None,
                },
            )
            .unwrap_err();
            assert!(
                err.to_string().contains("gone"),
                "unexpected error for `{bad}`: {err}"
            );
        }

        // Symlinked steery/started directory blocks Turns::opened.
        std::fs::create_dir_all(root.join("steery")).unwrap();
        symlink(&outside, root.join("steery/started")).unwrap();
        let turns = Turns {
            root: Some(root.clone()),
        };
        assert!(crate::turn::Host::opened(&turns, "11111111-1111-4111-8111-111111111111").is_err());

        let _ = std::fs::remove_dir_all(&base);
    }
}
