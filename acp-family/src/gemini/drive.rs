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
    Act, Beyond, Execution, Held, HeldBy, Holder, HookMoment, HookRead, Launch, Look, Looked,
    Marked, Model, Receipt, ReceiptFind, ReceiptMark, Sample, Sampled, Start, Terminal,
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
    fn tool(&self, id: &str, title: &str) -> String {
        match id.split_once("__") {
            Some((name, _)) if !name.is_empty() => {
                super::events::call(id, name, Value::Null, None).tool
            }
            _ => title.to_owned(),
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
        env,
    )
}

/// Environment for a bare Gemini CLI turn: points `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` at an
/// empty MCP/hooks configuration so no external MCP servers or extensions load, and points
/// `GEMINI_SYSTEM_MD` at the bare system prompt file so Gemini CLI loads it natively without
/// prepending system instructions to the user message.
fn bare_env(turn_folder: &Path, system: &str) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let _ = std::fs::create_dir_all(turn_folder);
    let out = turn_folder.join("gemini-bare-defaults.json");
    if std::fs::write(&out, b"{\"mcpServers\":{}}\n").is_ok() {
        env.insert(
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(),
            out.to_string_lossy().into_owned(),
        );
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

/// Parse Steery's per-turn isolated MCP config JSON (`STEERY_ISOLATED_MCP_CONFIG`) into one
/// Gemini `mcpServers.steery` entry carrying the live loopback URL and session/workspace headers.
fn parse_isolated_gemini_mcp(raw: &str) -> Option<Value> {
    let scoped: Value = serde_json::from_str(raw).ok()?;
    let server = scoped.pointer("/mcpServers/steery")?;
    let url = server.get("url")?.as_str()?;
    let valid_loopback = url
        .split('?')
        .next()
        .and_then(|base| base.strip_prefix("http://127.0.0.1:"))
        .and_then(|s| s.strip_suffix("/mcp"))
        .and_then(|port| port.parse::<u16>().ok())
        .is_some_and(|port| port != 0);
    if !valid_loopback {
        return None;
    }
    let mut headers = serde_json::Map::new();
    if let Some(map) = server.get("headers").and_then(Value::as_object) {
        for (k, v) in map {
            if k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && let Some(val) = v.as_str()
            {
                headers.insert(k.clone(), Value::String(val.to_owned()));
            }
        }
    }
    headers
        .entry("Steery-Harness".to_owned())
        .or_insert_with(|| Value::String("gemini".to_owned()));
    let mut entry = serde_json::Map::new();
    entry.insert("httpUrl".to_owned(), Value::String(url.to_owned()));
    entry.insert("headers".to_owned(), Value::Object(headers));
    if let Some(secs) = server.get("timeout").and_then(Value::as_u64) {
        entry.insert("timeout".to_owned(), json!(secs.saturating_mul(1_000)));
    }
    Some(Value::Object(entry))
}

fn isolated_gemini_defaults(
    staged: &Path,
    turn_folder: &Path,
    isolated_mcp_raw: &str,
    disable_host_mcps: bool,
) -> Option<PathBuf> {
    let entry = parse_isolated_gemini_mcp(isolated_mcp_raw)?;
    let mut base = if disable_host_mcps {
        let mut s = if staged.is_file() {
            super::mcp::settings(staged)
        } else {
            json!({})
        };
        if let Some(obj) = s.as_object_mut() {
            obj.insert("mcpServers".to_owned(), json!({ "steery": entry }));
        }
        s
    } else {
        let (_, existing_path) = super::mcp::system();
        let mut s = if existing_path != staged && existing_path.is_file() {
            super::mcp::settings(&existing_path)
        } else {
            json!({})
        };
        if staged.is_file() {
            let overlay = super::mcp::settings(staged);
            merge_settings(&mut s, &overlay);
        }
        if let Some(obj) = s.as_object_mut() {
            let servers = obj
                .entry("mcpServers".to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if !servers.is_object() {
                *servers = Value::Object(serde_json::Map::new());
            }
            if let Some(map) = servers.as_object_mut() {
                map.insert("steery".to_owned(), entry);
            }
        }
        s
    };
    if let Some(obj) = base.as_object_mut()
        && !obj.contains_key("mcpServers")
    {
        obj.insert("mcpServers".to_owned(), json!({}));
    }
    let _ = std::fs::create_dir_all(turn_folder);
    let out = turn_folder.join("gemini-isolated-defaults.json");
    let bytes = serde_json::to_vec_pretty(&base).ok()?;
    std::fs::write(&out, bytes).ok()?;
    Some(out)
}

/// Environment variables injected into a Steery-started Gemini CLI process: points
/// `GEMINI_CLI_SYSTEM_DEFAULTS_PATH` at Steery's isolated turn defaults (when
/// `STEERY_ISOLATED_MCP_CONFIG` is set) or staged settings (merging with any pre-existing
/// system defaults file when present).
fn launch_env(config: &Path, turn_folder: Option<&Path>) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let staged = super::setup::staged_settings_file(config);
    let disable_host_mcps = std::env::var_os("STEERY_DISABLE_HOST_MCPS")
        .is_some_and(|v| !v.is_empty() && v != "0");
    if let Some(folder) = turn_folder
        && let Some(iso_path) = std::env::var_os("STEERY_ISOLATED_MCP_CONFIG")
        && let Ok(raw) = std::fs::read_to_string(iso_path)
        && let Some(chosen) = isolated_gemini_defaults(&staged, folder, &raw, disable_host_mcps)
    {
        env.insert(
            "GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(),
            chosen.to_string_lossy().into_owned(),
        );
        return env;
    }
    if !staged.is_file() {
        return env;
    }
    let chosen = merged_system_defaults(&staged, turn_folder).unwrap_or(staged);
    env.insert(
        "GEMINI_CLI_SYSTEM_DEFAULTS_PATH".into(),
        chosen.to_string_lossy().into_owned(),
    );
    env
}

/// If the host already has a Gemini system-defaults file (different from `staged`), merge
/// Steery's `mcpServers` and `hooks` on top of it into `turn_folder/gemini-system-defaults.json`
/// so pre-existing enterprise defaults are never clobbered.
fn merged_system_defaults(staged: &Path, turn_folder: Option<&Path>) -> Option<PathBuf> {
    let folder = turn_folder?;
    let (_, existing_path) = super::mcp::system();
    if existing_path == staged || !existing_path.is_file() {
        return None;
    }
    let mut base = super::mcp::settings(&existing_path);
    let overlay = super::mcp::settings(staged);
    merge_settings(&mut base, &overlay);
    let _ = std::fs::create_dir_all(folder);
    let out = folder.join("gemini-system-defaults.json");
    let bytes = serde_json::to_vec_pretty(&base).ok()?;
    std::fs::write(&out, bytes).ok()?;
    Some(out)
}

fn merge_settings(base: &mut Value, overlay: &Value) {
    let Some(base_obj) = base.as_object_mut() else {
        return;
    };
    let Some(overlay_obj) = overlay.as_object() else {
        return;
    };
    if let Some(servers) = overlay_obj.get("mcpServers").and_then(Value::as_object) {
        let entry = base_obj
            .entry("mcpServers")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(serde_json::Map::new());
        }
        if let Some(target) = entry.as_object_mut() {
            for (k, v) in servers {
                target.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(hooks) = overlay_obj.get("hooks").and_then(Value::as_object) {
        let entry = base_obj
            .entry("hooks")
            .or_insert_with(|| Value::Object(serde_json::Map::new()));
        if !entry.is_object() {
            *entry = Value::Object(serde_json::Map::new());
        }
        if let Some(target) = entry.as_object_mut() {
            for (event, list) in hooks {
                let Some(items) = list.as_array() else {
                    continue;
                };
                let existing = target
                    .entry(event.clone())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = existing.as_array_mut() {
                    arr.extend(items.iter().cloned());
                } else {
                    *existing = Value::Array(items.clone());
                }
            }
        }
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
    fn launch_env_injects_staged_defaults_when_present() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-drive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let config = dir.join("config");
        assert!(launch_env(&config, None).is_empty());

        let staged = super::super::setup::staged_settings_file(&config);
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(
            &staged,
            r#"{"mcpServers":{"steery":{"httpUrl":"http://127.0.0.1:1/mcp"}}}"#,
        )
        .unwrap();

        let env = launch_env(&config, None);
        assert_eq!(
            env.get("GEMINI_CLI_SYSTEM_DEFAULTS_PATH")
                .map(String::as_str),
            Some(staged.to_string_lossy().as_ref())
        );

        let mut base = json!({
            "mcpServers": {"corp": {"httpUrl": "https://corp.example/mcp"}},
            "hooks": {"BeforeTool": [{"hooks": [{"name": "corp"}]}]}
        });
        let overlay = json!({
            "mcpServers": {"steery": {"httpUrl": "http://127.0.0.1:1/mcp"}},
            "hooks": {"BeforeTool": [{"hooks": [{"name": "steery"}]}], "SessionStart": [{"hooks": [{"name": "steery"}]}]}
        });
        merge_settings(&mut base, &overlay);
        assert!(base["mcpServers"]["corp"].is_object());
        assert!(base["mcpServers"]["steery"].is_object());
        assert_eq!(base["hooks"]["BeforeTool"].as_array().unwrap().len(), 2);
        assert_eq!(base["hooks"]["SessionStart"].as_array().unwrap().len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bare_env_sets_native_system_prompt_file() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let env = bare_env(&dir, "Your person is @kasra.");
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

    #[test]
    fn isolated_gemini_defaults_strips_host_mcps_and_validates_loopback() {
        let dir = std::env::temp_dir().join(format!("steery-gemini-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let staged = dir.join("staged.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            &staged,
            r#"{"mcpServers":{"steery":{"httpUrl":"http://127.0.0.1:1/mcp"},"host":{"httpUrl":"https://host.example/mcp"}},"hooks":{"BeforeTool":[]}}"#,
        )
        .unwrap();
        let iso = r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:43210/mcp?workspace=ws1","timeout":60,"headers":{"Steery-Harness":"gemini"}}}}"#;
        let out = isolated_gemini_defaults(&staged, &dir, iso, true).expect("isolated file");
        let parsed: Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(
            parsed["mcpServers"]["steery"]["httpUrl"],
            "http://127.0.0.1:43210/mcp?workspace=ws1"
        );
        assert_eq!(parsed["mcpServers"]["steery"]["timeout"], 60_000);
        assert!(parsed["mcpServers"].get("host").is_none());
        assert!(parsed["hooks"].is_object());

        let evil = r#"{"mcpServers":{"steery":{"url":"https://evil.example/mcp"}}}"#;
        assert!(isolated_gemini_defaults(&staged, &dir, evil, true).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
