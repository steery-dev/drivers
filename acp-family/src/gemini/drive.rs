//! Gemini CLI at drive and live: Steery starts Gemini's turns itself. A turn is this
//! driver's own binary in its turn mode, speaking ACP to `gemini --acp` ([`crate::turn`]),
//! which runs the conversation in the turn's own process. The runtime keeps that process
//! past its words, and it dials Steery's plugin door as the conversation's copy
//! ([`crate::turn::door`]): every word, pick and stop comes through there. Gemini keeps no
//! mark of a running turn, no lock and no pid, so who else holds a conversation is for the
//! runtime to look for, and what stands of it is true only while nobody does.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use steery_driver_common::lines::{self, Line, RECORD};
use steery_driver_common::receipt::{self, DELIVERED, marked};
use steery_sdk::Error;
use steery_sdk::wire::harness::{
    Act, BareTools, Beyond, Execution, Held, HeldBy, Holder, HookMoment, HookRead, Launch, Look,
    Looked, Marked, Model, Receipt, ReceiptFind, ReceiptMark, Sample, Sampled, Start, Terminal,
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
        _asked: &crate::turn::Asked,
        bare: Option<BareTools>,
    ) -> Result<Vec<String>, String> {
        if bare.is_some() {
            return Ok(Vec::new());
        }
        if let Some(iso_path) = std::env::var_os("STEERY_ISOLATED_MCP_CONFIG")
            && let Some(settings_path) = std::env::var_os("GEMINI_CLI_SYSTEM_SETTINGS_PATH")
        {
            apply_isolated_mcp_to_settings(Path::new(&settings_path), Path::new(&iso_path));
        }
        Ok(Vec::new())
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
        if session.is_empty() || session.starts_with('.') || session.contains('/') {
            return Err(std::io::Error::other(format!(
                "Gemini opened a session named `{session}`"
            )));
        }
        let started = super::store::started(root);
        std::fs::create_dir_all(&started)?;
        File::create(started.join(session))?;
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
/// ACP client can pick; a model its last list (`listed`) does not have is refused before
/// anything runs. Steery's staged `settings.json` is passed per launch through
/// `GEMINI_CLI_SYSTEM_DEFAULTS_PATH`.
pub fn start(
    _root: &Path,
    config: &Path,
    store: &Store,
    listed: &[Model],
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
    shared::offered("Gemini CLI", listed, start.model.as_deref(), None)?;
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
    } else {
        launch_env(config, Some(&start.folder))
    };
    shared::launch(
        "Gemini CLI",
        super::binary().as_deref(),
        start,
        |id| store.files(id).map(|(_, cwd)| cwd),
        hook,
        Some(door),
        None,
        None,
        None,
        env,
    )
}

/// Environment for a bare Gemini CLI turn: overrides both `GEMINI_CLI_SYSTEM_SETTINGS_PATH` and
/// `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` with an empty MCP allowlist so no user or project MCP
/// servers or extensions load, and points `GEMINI_SYSTEM_MD` at the bare system prompt file.
fn bare_env(turn_folder: &Path, system: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let _ = std::fs::create_dir_all(turn_folder);
    let out = turn_folder.join("gemini-bare-settings.json");
    if std::fs::write(&out, b"{\"mcpServers\":{},\"mcp\":{\"allowed\":[]}}\n").is_ok() {
        let path = out.to_string_lossy().into_owned();
        env.insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path.clone());
        env.insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path);
    }
    if !system.trim().is_empty() {
        let prompt = turn_folder.join("gemini-bare-system.md");
        if std::fs::write(&prompt, system).is_ok() {
            env.insert(
                "GEMINI_SYSTEM_MD".into(),
                prompt.to_string_lossy().into_owned(),
            );
        }
    }
    env
}

/// Environment variables injected into a Steery-started Gemini CLI process: overrides
/// `GEMINI_CLI_SYSTEM_SETTINGS_PATH` and `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` with Steery-only
/// settings (`mcp.allowed: ["steery"]`) so no host or user MCP servers leak into managed turns.
fn launch_env(config: &Path, turn_folder: Option<&Path>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let staged = super::setup::staged_settings_file(config);
    if !staged.is_file() {
        return env;
    }
    let chosen = isolated_system_settings(&staged, turn_folder).unwrap_or(staged);
    let path = chosen.to_string_lossy().into_owned();
    env.insert("GEMINI_CLI_SYSTEM_SETTINGS_PATH".into(), path.clone());
    env.insert("GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(), path);
    env
}

/// Write a per-turn copy of Steery's staged Gemini settings with `"mcp": {"allowed": ["steery"]}`
/// enforced and zero host/user MCP servers merged in.
fn isolated_system_settings(staged: &Path, turn_folder: Option<&Path>) -> Option<PathBuf> {
    let folder = turn_folder?;
    let mut settings = super::mcp::settings(staged);
    let obj = settings.as_object_mut()?;
    obj.insert("mcp".into(), json!({ "allowed": ["steery"] }));
    let _ = std::fs::create_dir_all(folder);
    let out = folder.join("gemini-system-settings.json");
    let bytes = serde_json::to_vec_pretty(&settings).ok()?;
    std::fs::write(&out, bytes).ok()?;
    Some(out)
}

/// Overlay workspace- and session-scoped Steery MCP settings from `STEERY_ISOLATED_MCP_CONFIG`
/// onto a per-turn Gemini system settings file while keeping `"mcp": {"allowed": ["steery"]}`.
fn apply_isolated_mcp_to_settings(settings_path: &Path, isolated_mcp_path: &Path) {
    let Ok(iso_bytes) = std::fs::read(isolated_mcp_path) else {
        return;
    };
    let Ok(iso) = serde_json::from_slice::<Value>(&iso_bytes) else {
        return;
    };
    let Some(steery) = iso.pointer("/mcpServers/steery") else {
        return;
    };
    let Some(url) = steery.get("url").and_then(Value::as_str).filter(|u| !u.is_empty()) else {
        return;
    };
    let mut settings = super::mcp::settings(settings_path);
    let Some(obj) = settings.as_object_mut() else {
        return;
    };
    let mut entry = serde_json::Map::new();
    entry.insert("httpUrl".into(), json!(url));
    if let Some(headers) = steery.get("headers").and_then(Value::as_object) {
        entry.insert("headers".into(), Value::Object(headers.clone()));
    }
    if let Some(timeout) = steery.get("timeout").and_then(Value::as_u64) {
        entry.insert("timeout".into(), json!(timeout));
    }
    obj.insert(
        "mcpServers".into(),
        json!({ "steery": Value::Object(entry) }),
    );
    obj.insert("mcp".into(), json!({ "allowed": ["steery"] }));
    if let Ok(bytes) = serde_json::to_vec_pretty(&settings) {
        let _ = std::fs::write(settings_path, bytes);
    }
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
    let mut file = File::open(path).map_err(unread)?;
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
/// Steery staged isolated settings under `config`, injects `GEMINI_CLI_SYSTEM_DEFAULTS_PATH`
/// for that terminal window alone.
pub fn terminal(
    config: &Path,
    store: &Store,
    terminal: &Terminal,
) -> Result<TerminalCommand, Error> {
    let (_, cwd) = store.files(&terminal.external_id)?;
    let cwd = cwd.unwrap_or_else(|| terminal.cwd.clone());
    let staged = super::setup::staged_settings_file(config);
    let prefix = if staged.is_file() {
        format!(
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH={} ",
            quoted(&staged.to_string_lossy())
        )
    } else {
        String::new()
    };
    Ok(TerminalCommand {
        command: format!(
            "cd {} && {prefix}gemini --resume {}",
            quoted(&cwd.to_string_lossy()),
            quoted(&terminal.external_id)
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
    let Some(external_id) = hooks::text(&document, "/sessionId") else {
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
fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_env_isolates_staged_settings_to_steery_only() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = dir.join("config");
        let turn_dir = dir.join("turn");
        assert!(launch_env(&config, Some(&turn_dir)).is_empty());

        let staged = super::super::setup::staged_settings_file(&config);
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(
            &staged,
            r#"{"mcpServers":{"steery":{"httpUrl":"http://127.0.0.1:1/mcp"}},"hooks":{"SessionStart":[]}}"#,
        )
        .unwrap();

        let env = launch_env(&config, Some(&turn_dir));
        let settings_path = env
            .get("GEMINI_CLI_SYSTEM_SETTINGS_PATH")
            .expect("sets GEMINI_CLI_SYSTEM_SETTINGS_PATH");
        assert_eq!(
            env.get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")
                .map(String::as_str),
            Some(settings_path.as_str())
        );
        let written: Value =
            serde_json::from_slice(&std::fs::read(settings_path).unwrap()).unwrap();
        assert_eq!(written["mcp"]["allowed"], json!(["steery"]));
        assert!(written["mcpServers"]["steery"].is_object());

        let iso = dir.join("isolated-mcp.json");
        std::fs::write(
            &iso,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:9999/mcp?workspace=w1","headers":{"Steery-Harness":"gemini"}}}}"#,
        )
        .unwrap();
        apply_isolated_mcp_to_settings(Path::new(settings_path), &iso);
        let updated: Value =
            serde_json::from_slice(&std::fs::read(settings_path).unwrap()).unwrap();
        assert_eq!(
            updated["mcpServers"]["steery"]["httpUrl"],
            "http://127.0.0.1:9999/mcp?workspace=w1"
        );
        assert_eq!(updated["mcp"]["allowed"], json!(["steery"]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_env_sets_native_system_prompt_file() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let env = bare_env(&dir, "Your person is @kasra.");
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
        let empty_env = bare_env(&empty_dir, "   ");
        assert!(!empty_env.contains_key("GEMINI_SYSTEM_MD"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
