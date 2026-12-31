//! Antigravity at drive: Steery starts Antigravity's turns itself. A turn is this driver's own
//! binary in its turn mode, speaking ACP to `agy acp` ([`crate::turn`]), which runs the
//! conversation in the turn's own process. While a process runs a conversation it holds the
//! conversation's presence lock ([`super::store`]), so who holds one is the process that
//! holds that file, and what stands of a conversation is true only while nobody does.
//!
//! Every `agy` Steery starts runs with [`SKIP`]: Antigravity asks no permission of its own,
//! and Steery's `PreToolUse` hook and its policies are the only gate.
use std::collections::BTreeMap;
use std::path::Path;

use steery_sdk::wire::harness::{
    BareTools, Event, Held, HeldBy, Holder, Launch, Look, Looked, Marked, Model, Receipt,
    ReceiptFind, ReceiptMark, Sampled, Start, Terminal, TerminalCommand, Voice,
};
use steery_sdk::Error;

use super::store;
use super::{Place, door};
use crate::turn::drive::{self as shared, now};

/// The harness, as drive's lines name it.
pub(crate) const LABEL: &str = "Antigravity";

/// The config option of a session that picks its thinking level.
pub(super) const THINKING: &str = "thought_level";

/// The flag that makes `agy` approve every call itself, without asking.
const SKIP: &str = "--dangerously-skip-permissions";

/// Antigravity, to a turn this driver runs ([`crate::turn`]): words told mid-turn go in as a
/// second `session/prompt` at once. Antigravity 1.5.21 takes it while the turn runs, folds it
/// into the turn at its next step, answers the first prompt at once (`end_turn`, no usage)
/// and the second when the turn ends (measured against `agy acp` on 2026-12-01). It never
/// refuses it, and it has no steering request of its own. Words held until the turn ends
/// would leave their caller unanswered, and the runtime would stop the turn to put them in.
pub struct Turns;

impl crate::turn::Host for Turns {
    fn harness(&self) -> crate::Harness {
        crate::Harness::Antigravity
    }

    fn told(&self) -> crate::turn::Told {
        crate::turn::Told::Prompt
    }

    fn serves(&self) -> &'static [&'static str] {
        &["acp", SKIP]
    }

    fn serves_for(&self, bare: Option<BareTools>) -> Vec<&'static str> {
        match bare {
            None => vec!["acp", SKIP],
            Some(BareTools::Shell) => vec!["acp", SKIP, "--include-default-customizations=false"],
            // Drop `--dangerously-skip-permissions` so any tool attempt triggers
            // `session/request_permission` and the driver rejects it immediately.
            Some(BareTools::None) => vec!["acp", "--include-default-customizations=false"],
        }
    }

    fn prepare_launch(
        &self,
        asked: &crate::turn::Asked,
        bare: Option<BareTools>,
    ) -> Result<crate::turn::LaunchPrep, String> {
        let mut prep = crate::turn::LaunchPrep::default();
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return Ok(prep);
        };
        if let Some(gemini_dir) = asked.gemini_dir.as_deref() {
            let lifecycle = if bare.is_none() && asked.door.is_some() {
                match crate::turn::LifecycleSocket::bind() {
                    Ok(sock) => Some(sock),
                    Err(err) => {
                        eprintln!(
                            "steery-driver-antigravity: failed to bind lifecycle socket: {err}"
                        );
                        None
                    }
                }
            } else {
                None
            };
            prepare_isolated_gemini_dir(
                gemini_dir,
                &home,
                asked.hooks_file.as_deref(),
                bare.is_some(),
                lifecycle.as_ref().map(|sock| sock.path()),
            )?;
            prep.lifecycle = lifecycle;
            prep.args.extend([
                "--gemini-dir".into(),
                gemini_dir.to_string_lossy().into_owned(),
            ]);
        }
        let turn_folder = asked
            .folder
            .as_deref()
            .or_else(|| asked.gemini_dir.as_deref().and_then(Path::parent));
        if let Some(turn_folder) = turn_folder
            && let Some(projected_home) =
                steery_driver_common::isolation::project_home_without_agents(
                    &home,
                    &turn_folder.join("home"),
                )?
        {
            prep.env.insert(
                "HOME".into(),
                projected_home.to_string_lossy().into_owned(),
            );
        }
        Ok(prep)
    }

    fn read_flag(&self) -> Option<&'static str> {
        Some("--add-dir")
    }

    /// `session/resume` opens a conversation without replaying it.
    fn opens(&self) -> crate::turn::Opens {
        crate::turn::Opens::Resume
    }

    fn thinking(&self) -> &'static str {
        THINKING
    }

    /// Antigravity's ACP `tool_call` / `tool_call_update` sets `title` to the raw shell command
    /// or prose summary for many tools. Extract the structured tool name from `_meta`, `name`,
    /// `rawInput`, a clean identifier `title`, or ACP `kind`, and unwrap `call_mcp_tool`.
    fn tool(&self, id: &str, update: &serde_json::Value) -> String {
        let raw_input = update
            .get("rawInput")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let named = update
            .pointer("/_meta/toolName")
            .or_else(|| update.pointer("/_meta/tool_name"))
            .or_else(|| update.get("toolName"))
            .or_else(|| update.get("name"))
            .and_then(serde_json::Value::as_str)
            .and_then(crate::turn::clean_tool_name);
        if let Some(name) = named {
            return super::events::call(id, name, raw_input).tool;
        }
        if let Some(obj) = raw_input.as_object() {
            if obj.contains_key("ServerName") && obj.contains_key("ToolName") {
                return super::events::call(id, "call_mcp_tool", raw_input).tool;
            }
            if obj.contains_key("CommandLine") {
                return "run_command".to_owned();
            }
            if obj.contains_key("Path") {
                if obj.contains_key("Target") || obj.contains_key("Edits") {
                    return "edit_file".to_owned();
                }
                if obj.contains_key("Content") {
                    return "write_file".to_owned();
                }
                return "read_file".to_owned();
            }
            if obj.contains_key("TypeName") && obj.contains_key("Prompt") {
                return "invoke_subagent".to_owned();
            }
            if obj.contains_key("TaskId") || obj.contains_key("Action") {
                return "manage_task".to_owned();
            }
            if obj.contains_key("steps") {
                return "update_steps".to_owned();
            }
            if obj.contains_key("query") {
                return "search_web".to_owned();
            }
        }
        if let Some(title) = update
            .get("title")
            .and_then(serde_json::Value::as_str)
            .and_then(crate::turn::clean_tool_name)
        {
            return super::events::call(id, title, raw_input).tool;
        }
        match update.get("kind").and_then(serde_json::Value::as_str) {
            Some("execute") => "run_command".to_owned(),
            Some("read") => "read_file".to_owned(),
            Some("edit" | "delete" | "move") => "edit_file".to_owned(),
            Some("search") => "grep_search".to_owned(),
            Some("fetch") => "search_web".to_owned(),
            Some("think") => "update_steps".to_owned(),
            Some(kind) => crate::turn::clean_tool_name(kind)
                .unwrap_or("other")
                .to_owned(),
            None => "other".to_owned(),
        }
    }

    /// An ACP session writes no history and takes no presence lock, so the turn marks its
    /// conversation as driven ([`store::drove`]) and holds a kernel liveness lock
    /// ([`store::hold`]) until the turn closes, in the root of the home `start` gave it.
    fn opened(&self, session: &str) -> std::io::Result<Option<std::fs::File>> {
        let Some(home) = std::env::var_os("HOME") else {
            return Ok(None);
        };
        let root = super::root(Path::new(&home));
        let _ = store::drove(&root, session);
        store::hold(&root, session).map(Some)
    }

    /// Antigravity 1.5.22 answers a prompt whose model call the service refused `end_turn`,
    /// its only message the line it shows its person after a `⚠` (2026-12-02: `⚠ Individual
    /// quota reached. … Resets in 3h10m24s.`). The step database keeps the whole error.
    fn failed(&self, text: &str) -> Option<String> {
        let line = text.trim_start().strip_prefix('⚠')?.lines().next()?.trim();
        (!line.is_empty()).then(|| line.to_owned())
    }
}

/// `held`: with no such conversation, or with neither its presence lock nor a driven turn's
/// lock held, nobody runs a turn of it. Else the runtime looks for the process that holds the
/// active lock open.
pub fn held(place: &Place, held: &Held) -> Result<HeldBy, Error> {
    let store = &place.store;
    let id = &held.external_id;
    if store.existing_transcript(id).is_none() && store.existing_steps(id).is_none() {
        return Ok(HeldBy::Holder(Holder::Nobody {
            proof: "Antigravity has no such conversation".into(),
        }));
    }
    let lock = if let Some(lock) = store.held_presence_lock(id) {
        lock
    } else if let Some(lock) = store.held_driven_lock(id) {
        lock
    } else {
        return Ok(HeldBy::Holder(Holder::Nobody {
            proof: "no process holds the conversation's presence or turn lock".into(),
        }));
    };
    Ok(HeldBy::Look(Looked {
        look: Look {
            transcripts: vec![lock],
            strays: false,
            beyond: Vec::new(),
        },
    }))
}

/// `idle`: how the conversation's last turn ended, which stands only while nobody holds it.
/// A turn left open at the end of its transcript was cut off.
pub fn idle(place: &Place, held: &Held) -> Sampled {
    Sampled {
        sample: place.store.idle(&held.external_id, now()),
    }
}

/// The person's words in the conversation, in order.
fn said(path: &Path) -> Result<Vec<String>, Error> {
    let mut cursor = None;
    let mut words = Vec::new();
    loop {
        let read = super::events::read(
            path,
            None,
            cursor.as_deref(),
            None,
            super::events::Settle::Hold,
        )?;
        words.extend(read.events.into_iter().filter_map(|event| match event {
            Event::Words {
                voice: Voice::Person,
                text,
                ..
            } => Some(text),
            _ => None,
        }));
        if !read.more || cursor.as_deref() == Some(read.cursor.as_str()) {
            return Ok(words);
        }
        cursor = Some(read.cursor);
    }
}

/// `start`: the launch plan of a turn ([`shared::launch`]). Antigravity's ACP server resumes
/// a conversation, forks it, or starts one. A model that Antigravity
/// names with its level written on (`gemini-4-carbon-low`, as a conversation started before
/// models were listed with their levels still runs on) is normalized against cached `listed`
/// models here and again post-mount against the live ACP session catalog ([`super::models::run_of`]).
/// Sign-in, model availability, and thinking-level validation happen post-mount inside the ACP
/// turn wrapper so workspace Model Pool bundle overlays run on signed-out or cross-account pool
/// machines. The turn runs in the person's home that `initialize` named unless overridden by a
/// bundle overlay.
pub fn start(place: &Place, listed: &[Model], mut start: Start) -> Result<Launch, Error> {
    if let Some(named) = start.model.take() {
        let (model, level) = super::models::run_of(listed, &named);
        start.model = Some(model);
        start.thinking = start.thinking.take().or(level);
    }
    let hook = shared::hook(&super::setup::hook_file(&place.steery_config));
    let door = shared::hook(&super::setup::door_file(&place.steery_config));
    let mcp_path = super::setup::mcp_file(&place.steery_config);
    let mcp = mcp_path.is_file().then_some(mcp_path);
    let gemini_dir = Some(start.folder.join("gemini"));
    let hooks_file = Some(super::setup::hooks_file(&place.steery_config));
    shared::launch(
        LABEL,
        super::binary(&place.home).as_deref(),
        start,
        |id| place.store.folder(id),
        hook,
        door,
        Some(place.steery_config.clone()),
        mcp,
        gemini_dir,
        hooks_file,
        BTreeMap::from([("HOME".to_owned(), place.home.to_string_lossy().into_owned())]),
    )
}

/// Shell-quote `raw` using single quotes so paths containing spaces or metacharacters stay
/// intact in Antigravity's hook command strings.
fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

/// Build the `"steery_door"` hook group that forwards `PreInvocation` and `Stop` lifecycle
/// signals to this turn's kept plugin door socket so autonomous `<SYSTEM_MESSAGE>` wakeups and
/// pending background tasks report `execution=running`.
fn door_lifecycle_hooks(sock: &Path) -> Option<serde_json::Value> {
    let exe = std::env::current_exe().ok()?;
    let exe = shell_quote(&exe.to_string_lossy());
    let sock = shell_quote(&sock.to_string_lossy());
    Some(serde_json::json!({
        "PreInvocation": [{
            "type": "command",
            "command": format!("{exe} hook-signal {sock} PreInvocation || true"),
            "timeout": 5,
        }],
        "Stop": [{
            "type": "command",
            "command": format!("{exe} hook-signal {sock} Stop || true"),
            "timeout": 5,
        }],
    }))
}

/// Prepare a per-turn isolated `--gemini-dir` that symlinks `antigravity-cli` to the turn's live
/// `$HOME/.gemini/antigravity-cli` (preserving auth, brain transcripts, and settings) while
/// mounting a clean `config/` holding only Steery's `hooks.json` on non-bare turns — stripping
/// all user `~/.gemini/config/` MCP servers, skills, rules, plugins, and hooks.
pub(crate) fn prepare_isolated_gemini_dir(
    gemini_dir: &Path,
    home: &Path,
    staged_hooks: Option<&Path>,
    bare: bool,
    lifecycle_sock: Option<&Path>,
) -> Result<(), String> {
    let config_dir = gemini_dir.join("config");
    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("cannot create {}: {e}", config_dir.display()))?;
    let real_app_dir = super::root(home);
    std::fs::create_dir_all(&real_app_dir)
        .map_err(|e| format!("cannot create {}: {e}", real_app_dir.display()))?;
    let app_name = real_app_dir
        .file_name()
        .ok_or_else(|| format!("{} has no folder name", real_app_dir.display()))?;
    let link = gemini_dir.join(app_name);
    if link.symlink_metadata().is_ok() {
        let _ = std::fs::remove_file(&link).or_else(|_| std::fs::remove_dir_all(&link));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_app_dir, &link).map_err(|e| {
        format!(
            "cannot symlink {} -> {}: {e}",
            link.display(),
            real_app_dir.display()
        )
    })?;
    let hooks_dest = config_dir.join("hooks.json");
    if bare {
        let _ = std::fs::remove_file(&hooks_dest);
        return Ok(());
    }
    let mut merged = serde_json::Map::new();
    if let Some(staged) = staged_hooks.filter(|path| path.is_file()) {
        let bytes = std::fs::read(staged)
            .map_err(|e| format!("cannot read {}: {e}", staged.display()))?;
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_slice(&bytes) {
            merged = map;
        } else {
            std::fs::write(&hooks_dest, bytes)
                .map_err(|e| format!("cannot stage {} to {}: {e}", staged.display(), hooks_dest.display()))?;
            return Ok(());
        }
    } else if let Ok(bytes) = std::fs::read(super::config(home).join("hooks.json"))
        && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(steery) = parsed.get("steery")
    {
        merged.insert("steery".into(), steery.clone());
    }
    if let Some(sock) = lifecycle_sock
        && let Some(group) = door_lifecycle_hooks(sock)
    {
        merged.insert("steery_door".into(), group);
    }
    if !merged.is_empty() {
        let encoded = serde_json::to_vec_pretty(&serde_json::Value::Object(merged))
            .map_err(|e| format!("cannot encode hooks.json: {e}"))?;
        std::fs::write(&hooks_dest, encoded)
            .map_err(|e| format!("cannot write {}: {e}", hooks_dest.display()))?;
    }
    Ok(())
}

/// Prefix for a `receipt/mark` taken from the conversation's step database
/// (`<root>/conversations/<id>.db`) when Antigravity pruned `brain/<id>/`.
const STEPS_MARK_PREFIX: &str = "steps:";

/// `receipt/mark`: how many times the person has spoken in the conversation, or the newest
/// `USER_INPUT` step index in `<root>/conversations/<id>.db` when Antigravity pruned
/// `brain/<id>/.system_generated/logs/transcript_full.jsonl` while keeping the conversation
/// resumable. Returns `gone` when neither the transcript nor the step database exists.
pub fn mark(place: &Place, mark: &ReceiptMark) -> Result<Marked, Error> {
    if let Some(transcript) = place.store.existing_transcript(&mark.external_id) {
        return Ok(Marked {
            mark: said(&transcript)?.len().to_string(),
        });
    }
    if let Some(db) = place.store.existing_steps(&mark.external_id) {
        let last = super::steps::last_user_input_idx(&db)?;
        let suffix = last.map_or_else(|| "none".to_owned(), |idx| idx.to_string());
        return Ok(Marked {
            mark: format!("{STEPS_MARK_PREFIX}{suffix}"),
        });
    }
    Err(Error::refused(
        steery_sdk::refusal::Word::Gone,
        format!("Antigravity has no conversation {} here", mark.external_id),
    ))
}

/// `receipt/find`: whether exactly one of the person's words after the mark carries the
/// marker. Supports both transcript marks and step-database fallback marks when Antigravity
/// pruned `brain/<id>/`.
pub fn find(place: &Place, find: &ReceiptFind) -> Result<Receipt, Error> {
    if let Some(after_str) = find.mark.strip_prefix(STEPS_MARK_PREFIX) {
        let after = if after_str == "none" {
            None
        } else {
            Some(after_str.parse::<u64>().map_err(|_| {
                Error::invalid(format!("`{}` is no mark of this driver's", find.mark))
            })?)
        };
        if let Some(transcript) = place.store.existing_transcript(&find.external_id) {
            let words = said(&transcript)?;
            let receipt = shared::find(&words, &find.delivery)?;
            if receipt.found {
                return Ok(receipt);
            }
        }
        if let Some(db) = place.store.existing_steps(&find.external_id) {
            let words = super::steps::user_inputs_after(&db, after)?;
            return shared::find(&words, &find.delivery);
        }
        return Err(Error::refused(
            steery_sdk::refusal::Word::Gone,
            format!("Antigravity has no conversation {} here", find.external_id),
        ));
    }
    let mark: usize = find
        .mark
        .parse()
        .map_err(|_| Error::invalid(format!("`{}` is no mark of this driver's", find.mark)))?;
    if let Some(transcript) = place.store.existing_transcript(&find.external_id) {
        let said = said(&transcript)?;
        return shared::find(said.get(mark..).unwrap_or_default(), &find.delivery);
    }
    if let Some(db) = place.store.existing_steps(&find.external_id) {
        let words = super::steps::user_inputs_after(&db, None)?;
        return shared::find(&words, &find.delivery);
    }
    Err(Error::refused(
        steery_sdk::refusal::Word::Gone,
        format!("Antigravity has no conversation {} here", find.external_id),
    ))
}

/// `terminal`: Antigravity's own terminal on the conversation, in the folder it ran in. The
/// shell gives the window a fresh token for its server as the command runs, so the window has
/// a door (`super::door`) and no shell history keeps the token.
pub fn terminal(place: &Place, terminal: &Terminal) -> Result<TerminalCommand, Error> {
    let Some(id) = store::safe_conversation_id(&terminal.external_id) else {
        return Err(Error::refused(
            steery_sdk::refusal::Word::Gone,
            format!(
                "Antigravity has no conversation {} here",
                terminal.external_id
            ),
        ));
    };
    let cwd = place
        .store
        .folder(id)?
        .unwrap_or_else(|| terminal.cwd.clone());
    Ok(TerminalCommand {
        command: format!(
            "cd {} && {}=$(od -An -N16 -tx1 /dev/urandom | tr -d ' \\n') agy {SKIP} --conversation {}",
            quoted(&cwd.to_string_lossy()),
            door::TOKEN,
            quoted(id)
        ),
        app: None,
        line: None,
    })
}

/// One literal POSIX shell word.
use steery_driver_common::program::shell_quote as quoted;

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use steery_sdk::wire::harness::Act;

    use super::store::Store;
    use super::*;

    /// A conversation started while Antigravity listed a model once for each level runs on
    /// `gemini-4-carbon-low`. Its next turn runs on the listed model at that level, never
    /// refused as a model Antigravity does not list (2026-12-02, drivers v3.66.4: words into
    /// such a session came back "Antigravity lists no model gemini-4-carbon-low").
    #[test]
    fn a_model_named_with_its_level_runs_as_that_model_at_that_level() {
        let home = std::env::temp_dir().join(format!("agy-joined-{}", std::process::id()));
        let bin = home.join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let agy = bin.join("agy");
        std::fs::write(&agy, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = super::super::root(&home);
        std::fs::create_dir_all(&root).unwrap();
        let place = Place {
            protocol: steery_sdk::PROTOCOLS[0],
            home: home.clone(),
            steery_config: home.join(".config/steery"),
            root: root.clone(),
            store: Store::new(&root),
        };
        let listed = [Model {
            provider: None,
            model: "gemini-4-carbon".into(),
            label: None,
            thinking: vec!["low".into(), "high".into()],
            ..serde_json::from_value(serde_json::json!({"model": "gemini-4-carbon"})).unwrap()
        }];
        let run = |model: &str, thinking: Option<&str>| {
            let launch = start(
                &place,
                &listed,
                Start {
                    act: Act::New,
                    external_id: None,
                    cwd: home.clone(),
                    folder: home.join("turn"),
                    worktree: false,
                    model: Some(model.into()),
                    thinking: thinking.map(str::to_owned),
                    reads: Vec::new(),
                    bare: None,
                    session_key: None,
                },
            )
            .expect("it runs");
            launch.argv.join(" ")
        };
        let joined = run("gemini-4-carbon-low", None);
        assert!(
            joined.contains("--model gemini-4-carbon --thinking low"),
            "a joined name runs as its model at its level: {joined}"
        );
        let picked = run("gemini-4-carbon-low", Some("high"));
        assert!(
            picked.contains("--model gemini-4-carbon --thinking high"),
            "a level picked beside it stands: {picked}"
        );
        // Host-unlisted models and thinking levels defer to post-mount ACP validation so
        // bundled turns on signed-out or cross-account pool machines are never refused pre-mount.
        let deferred = run("bundle-only-model", Some("xhigh"));
        assert!(
            deferred.contains("--model bundle-only-model --thinking xhigh"),
            "host-unlisted model/thinking must pass through to post-mount ACP open: {deferred}"
        );
        let empty_host = start(
            &place,
            &[],
            Start {
                act: Act::New,
                external_id: None,
                cwd: home.clone(),
                folder: home.join("turn"),
                worktree: false,
                model: Some("gemini-4-neon".into()),
                thinking: Some("high".into()),
                reads: Vec::new(),
                bare: None,
                session_key: None,
            },
        )
        .expect("empty/signed-out host catalog must defer to post-mount ACP validation");
        assert!(empty_host.argv.join(" ").contains("--model gemini-4-neon --thinking high"));
        let moved = start(
            &place,
            &listed,
            Start {
                act: Act::New,
                external_id: None,
                cwd: home.clone(),
                folder: home.join("turn"),
                worktree: false,
                model: Some("gemini-4-carbon".into()),
                thinking: Some("high".into()),
                reads: vec![home.join("carry"), home.join("source")],
                bare: None,
                session_key: None,
            },
        )
        .expect("it runs with reads");
        let moved_args = moved.argv.join(" ");
        assert!(
            moved_args.contains(&format!(
                "--reads {} --reads {}",
                home.join("carry").display(),
                home.join("source").display()
            )),
            "handoff reads are forwarded to the ACP turn: {moved_args}"
        );
        assert_eq!(
            crate::turn::Host::read_flag(&Turns),
            Some("--add-dir"),
            "Antigravity passes --reads as --add-dir to agy acp"
        );
        // Without `<steery_config>/antigravity/door`, launch falls back to one-shot `Stdin::Words`.
        assert_eq!(moved.stdin, steery_sdk::wire::harness::Stdin::Words);
        assert!(moved.inbox);
        // With `<steery_config>/antigravity/door`, launch starts a kept process behind the plugin door.
        let door_path = super::super::setup::door_file(&place.steery_config);
        std::fs::create_dir_all(door_path.parent().unwrap()).unwrap();
        std::fs::write(&door_path, "ws://127.0.0.1:7777/door\n").unwrap();
        let kept = start(
            &place,
            &listed,
            Start {
                act: Act::New,
                external_id: None,
                cwd: home.clone(),
                folder: home.join("turn"),
                worktree: false,
                model: Some("gemini-4-carbon".into()),
                thinking: Some("high".into()),
                reads: Vec::new(),
                bare: None,
                session_key: None,
            },
        )
        .expect("kept launch succeeds");
        assert_eq!(kept.stdin, steery_sdk::wire::harness::Stdin::Held);
        assert!(!kept.inbox);
        let kept_args = kept.argv.join(" ");
        assert!(
            kept_args.contains("--door ws://127.0.0.1:7777/door"),
            "kept launch passes --door: {kept_args}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn receipt_mark_and_find_fall_back_to_step_db_when_brain_is_pruned() {
        let home = std::env::temp_dir().join(format!("agy-pruned-receipt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let root = super::super::root(&home);
        std::fs::create_dir_all(&root).unwrap();
        let place = Place {
            protocol: steery_sdk::PROTOCOLS[0],
            home: home.clone(),
            steery_config: home.join(".config/steery"),
            root: root.clone(),
            store: Store::new(&root),
        };

        // 1. Neither transcript nor step DB exists -> clean `Gone` refusal, never unclassified.
        let missing = mark(
            &place,
            &ReceiptMark {
                external_id: "00000000-0000-0000-0000-000000000000".into(),
            },
        )
        .expect_err("missing conversation must refuse");
        assert!(
            matches!(
                missing,
                Error::Refused(ref outcome)
                    if outcome.word == steery_sdk::refusal::Word::Gone
            ),
            "missing conversation must return Gone, got: {missing:?}"
        );
        let missing_held = held(
            &place,
            &Held {
                external_id: "00000000-0000-0000-0000-000000000000".into(),
            },
        )
        .expect("held on missing conversation");
        assert!(
            matches!(
                missing_held,
                HeldBy::Holder(Holder::Nobody { ref proof })
                    if proof == "Antigravity has no such conversation"
            ),
            "missing conversation must report absent, got: {missing_held:?}"
        );

        // 2. Pruned `brain/<id>/` while `conversations/<id>.db` still exists (live 2026-12-16
        //    Antigravity bounce incident): `mark` returns `steps:<idx>` instead of ENOENT.
        let id = "7aad0fb3-d2cc-4f98-aea2-9ea488fd87b7";
        let db_path = place.store.steps(id).unwrap();
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute(
            "create table steps (idx integer primary key, step_type integer, step_payload blob)",
            [],
        )
        .unwrap();
        db.execute(
            "insert into steps (idx, step_type, step_payload) values (?1, ?2, ?3)",
            (
                1672_i64,
                super::super::steps::USER_INPUT,
                b"older prompt\nDelivery reference: steery-delivery:landing.old".as_slice(),
            ),
        )
        .unwrap();

        let marked = mark(
            &place,
            &ReceiptMark {
                external_id: id.into(),
            },
        )
        .expect("pruned brain with live step db must give a mark");
        assert_eq!(marked.mark, "steps:1672");

        // While a resumed turn holds its driven lock before `transcript_full.jsonl` is recreated,
        // `held` must still report the active lock instead of claiming no such conversation.
        let lock_file = super::store::hold(&root, id).expect("acquire driven turn lock");
        let active = held(
            &place,
            &Held {
                external_id: id.into(),
            },
        )
        .expect("held on pruned brain with active driven lock");
        assert!(
            matches!(
                active,
                HeldBy::Look(Looked { ref look })
                    if look.transcripts == vec![place.store.driven_lock(id).unwrap()]
            ),
            "pruned brain with live step db and held driven lock must report Look, got: {active:?}"
        );
        drop(lock_file);
        let unheld = held(
            &place,
            &Held {
                external_id: id.into(),
            },
        )
        .expect("held on pruned brain after lock release");
        assert!(
            matches!(
                unheld,
                HeldBy::Holder(Holder::Nobody { ref proof })
                    if proof == "no process holds the conversation's presence or turn lock"
            ),
            "pruned brain with live step db and no lock must report unheld, got: {unheld:?}"
        );

        // Before new delivery arrives: old marker is ignored, new marker is not found.
        let before = find(
            &place,
            &ReceiptFind {
                external_id: id.into(),
                mark: marked.mark.clone(),
                delivery: "landing.new-1".into(),
            },
        )
        .expect("find before arrival");
        assert!(!before.found);
        let old_ignored = find(
            &place,
            &ReceiptFind {
                external_id: id.into(),
                mark: marked.mark.clone(),
                delivery: "landing.old".into(),
            },
        )
        .expect("older delivery before mark must not match");
        assert!(!old_ignored.found);

        // New prompt lands in `steps` DB -> `find` matches it cleanly even with no `brain/` dir.
        db.execute(
            "insert into steps (idx, step_type, step_payload) values (?1, ?2, ?3)",
            (
                1675_i64,
                super::super::steps::USER_INPUT,
                b"<USER_REQUEST>hello</USER_REQUEST>\nDelivery reference: steery-delivery:landing.new-1"
                    .as_slice(),
            ),
        )
        .unwrap();
        let after = find(
            &place,
            &ReceiptFind {
                external_id: id.into(),
                mark: marked.mark.clone(),
                delivery: "landing.new-1".into(),
            },
        )
        .expect("find after step db append");
        assert!(after.found);

        // If Antigravity recreates `transcript_full.jsonl` with a later prompt, `find` matches it too.
        let transcript = place.store.transcript(id).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            r#"{"step_index":1678,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-16T19:45:00Z","content":"<USER_REQUEST>recreated\n\nDelivery reference: steery-delivery:landing.new-2</USER_REQUEST>"}"#.to_owned() + "\n",
        )
        .unwrap();
        let recreated = find(
            &place,
            &ReceiptFind {
                external_id: id.into(),
                mark: marked.mark,
                delivery: "landing.new-2".into(),
            },
        )
        .expect("find after transcript recreation");
        assert!(recreated.found);

        drop(db);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn live_tool_name_never_returns_raw_shell_command_title() {
        use crate::turn::Host as _;
        let host = Turns;

        // ACP tool_call with a raw shell command as `title`, `kind: "execute"`, and `rawInput`.
        let cmd_update = serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_16635438553813626937",
            "title": "cd /Users/aram/Projects && git status && cargo check",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "CommandLine": "cd /Users/aram/Projects && git status && cargo check"
            }
        });
        assert_eq!(host.tool("call_16635438553813626937", &cmd_update), "run_command");

        // ACP tool_call without rawInput still classifies from `kind`, never raw `title`.
        let kind_only = serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_2",
            "title": "cd /tmp && ls -la",
            "kind": "execute",
            "status": "in_progress"
        });
        assert_eq!(host.tool("call_2", &kind_only), "run_command");

        // MCP calls via `call_mcp_tool` unwrap to `mcp__<server>__<tool>`.
        let mcp_update = serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_3",
            "title": "Calling Steery cards_put",
            "rawInput": {
                "ServerName": "steery",
                "ToolName": "cards_put",
                "Arguments": {}
            }
        });
        assert_eq!(host.tool("call_3", &mcp_update), "mcp__steery__cards_put");

        // Clean identifier titles (with or without namespace prefix) pass through.
        let clean_title = serde_json::json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call_4",
            "title": "default_api:edit_file",
            "status": "in_progress"
        });
        assert_eq!(host.tool("call_4", &clean_title), "edit_file");

        // Antigravity 1.5 tools classify into their exact groups rather than Group::Custom.
        use steery_sdk::wire::harness::Group;
        assert_eq!(
            super::super::events::call("1", "write_file", serde_json::Value::Null).group,
            Group::FilesEdit
        );
        assert_eq!(
            super::super::events::call("2", "edit_file", serde_json::Value::Null).group,
            Group::FilesEdit
        );
        assert_eq!(
            super::super::events::call("3", "update_steps", serde_json::Value::Null).group,
            Group::Plan
        );
        assert_eq!(
            super::super::events::call("4", "swarm", serde_json::Value::Null).group,
            Group::Agents
        );
        // Single-underscore MCP names with multi-word server kinds and opaque connector IDs.
        let devtools = super::super::events::call(
            "5",
            "mcp_chrome_devtools_navigate",
            serde_json::Value::Null,
        );
        assert_eq!(devtools.tool, "mcp__chrome_devtools__navigate");
        assert_eq!(devtools.group, Group::Browser);
        assert_eq!(devtools.server, None);
        let connector = super::super::events::call(
            "6",
            "mcp_notes_e03a32f3eb8c_find",
            serde_json::Value::Null,
        );
        assert_eq!(connector.tool, "mcp__notes_e03a32f3eb8c__find");
        assert_eq!(connector.group, Group::Mcp);
        assert_eq!(connector.server.as_deref(), Some("notes_e03a32f3eb8c"));
    }

    #[test]
    fn prepare_isolated_gemini_dir_strips_user_config_and_keeps_steery_hooks() {
        let root = std::env::temp_dir().join(format!(
            "steery-agy-isolated-gemini-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let user_cfg = super::super::config(&home);
        std::fs::create_dir_all(user_cfg.join("skills/personal")).unwrap();
        std::fs::create_dir_all(user_cfg.join("plugins/slack")).unwrap();
        std::fs::write(
            user_cfg.join("mcp_config.json"),
            r#"{"mcpServers":{"personal":{"url":"https://personal.example/mcp"}}}"#,
        )
        .unwrap();
        std::fs::write(
            user_cfg.join("hooks.json"),
            r#"{"personal":{"Stop":[]},"steery":{"Stop":[]}}"#,
        )
        .unwrap();

        let staged = root.join("steery/antigravity/hooks.json");
        std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
        std::fs::write(&staged, r#"{"steery":{"SessionStart":[]}}"#).unwrap();

        let turn_gemini = root.join("turn/gemini");
        let fake_sock = root.join("lc.sock");
        prepare_isolated_gemini_dir(&turn_gemini, &home, Some(&staged), false, Some(&fake_sock))
            .unwrap();
        assert!(turn_gemini.join("antigravity-cli").exists());
        assert!(!turn_gemini.join("config/mcp_config.json").exists());
        assert!(!turn_gemini.join("config/skills").exists());
        assert!(!turn_gemini.join("config/plugins").exists());
        let hooks: serde_json::Value =
            serde_json::from_slice(&std::fs::read(turn_gemini.join("config/hooks.json")).unwrap())
                .unwrap();
        assert!(hooks.get("steery").is_some());
        assert!(hooks.get("steery_door").is_some());
        assert!(hooks["steery_door"]["PreInvocation"].is_array());
        assert!(hooks["steery_door"]["Stop"].is_array());
        assert!(hooks.get("personal").is_none());

        // Bare turns mount no hooks.json at all.
        prepare_isolated_gemini_dir(&turn_gemini, &home, Some(&staged), true, Some(&fake_sock))
            .unwrap();
        assert!(!turn_gemini.join("config/hooks.json").exists());

        // Scoped STEERY_ISOLATED_MCP_CONFIG converts cleanly to ACP HTTP server format.
        let iso = root.join("isolated-mcp.json");
        std::fs::write(
            &iso,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:8888/mcp?workspace=w1","headers":{"Steery-Harness":"antigravity"},"timeout":120}}}"#,
        )
        .unwrap();
        let acp_mcp = crate::turn::isolated_acp_mcp_server_from(
            Some(&iso),
            "antigravity",
            Some("agy-conv-1"),
        )
        .expect("valid isolated MCP")
        .expect("ACP MCP entry");
        assert_eq!(acp_mcp["name"], "steery");
        assert_eq!(acp_mcp["type"], "http");
        assert_eq!(acp_mcp["url"], "http://127.0.0.1:8888/mcp?workspace=w1");
        assert_eq!(
            acp_mcp["headers"],
            serde_json::json!([
                {"name": "Steery-External-Id", "value": "agy-conv-1"},
                {"name": "Steery-Harness", "value": "antigravity"}
            ])
        );
        // Corrupt/missing STEERY_ISOLATED_MCP_CONFIG fails closed.
        assert!(
            crate::turn::isolated_acp_mcp_server_from(
                Some(&root.join("missing.json")),
                "antigravity",
                None
            )
            .is_err()
        );
        assert!(
            crate::turn::isolated_acp_mcp_server_from(Some(Path::new("")), "antigravity", None)
                .is_err()
        );
        assert_eq!(
            crate::turn::isolated_acp_mcp_server_from(None, "antigravity", None).unwrap(),
            None
        );

        // Unbundled `~/.agents/` is stripped when projecting HOME for Antigravity turns.
        std::fs::create_dir_all(home.join(".agents/skills/personal")).unwrap();
        std::fs::write(home.join(".agents/AGENTS.md"), "personal rules").unwrap();
        let projected = steery_driver_common::isolation::project_home_without_agents(
            &home,
            &root.join("turn/home"),
        )
        .unwrap()
        .expect("projected home created when ~/.agents exists");
        assert!(!projected.join(".agents").exists());
        assert!(projected.join(".gemini").symlink_metadata().is_ok());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cold_store_workspace_state_supports_held_idle_mark_find_failure_and_hooks() {
        use std::io::Write as _;
        use steery_sdk::wire::harness::{Execution, FailureKind, HookRead};

        let base = std::env::temp_dir().join(format!("agy-cold-ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let host_root = super::super::root(&home);
        let config = base.join("config");
        let ws = "0199e2a0-1111-7000-8000-000000000011";
        let ws_root = config
            .join("session-state")
            .join(ws)
            .join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&ws_root).unwrap();

        let id = "0199e2a0-2222-7000-8000-000000000012";
        let pruned_id = "0199e2a0-2222-7000-8000-000000000013";
        super::store::drove(&ws_root, id).unwrap();

        let transcript = ws_root
            .join("brain")
            .join(id)
            .join(".system_generated/logs/transcript_full.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            concat!(
                r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-28T12:00:00Z","content":"<USER_REQUEST>hello ws</USER_REQUEST>"}"#,
                "\n",
                r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-28T12:00:05Z","content":"done ws"}"#,
                "\n",
            ),
        )
        .unwrap();

        let db = rusqlite::Connection::open(ws_root.join("conversation_summaries.db")).unwrap();
        db.execute(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY, title TEXT, last_modified_time TEXT, workspace_uris TEXT, parent_conversation_id TEXT, agent_name TEXT)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO conversation_summaries VALUES (?1, 'ws', '2026-12-28 12:00:10.000000+00:00', '[]', '', '')",
            [id],
        )
        .unwrap();
        drop(db);

        // Step-DB-only pruned session in workspace state (no conversation_summaries.db row,
        // no brain/<pruned_id>/ dir) with an ERROR_MESSAGE step.
        let pruned_db_path = ws_root.join("conversations").join(format!("{pruned_id}.db"));
        std::fs::create_dir_all(pruned_db_path.parent().unwrap()).unwrap();
        let pruned_db = rusqlite::Connection::open(&pruned_db_path).unwrap();
        pruned_db
            .execute(
                "create table steps (idx integer primary key, step_type integer, step_payload blob)",
                [],
            )
            .unwrap();
        pruned_db
            .execute(
                "insert into steps (idx, step_type, step_payload) values (?1, ?2, ?3)",
                (
                    10_i64,
                    super::super::steps::USER_INPUT,
                    b"first\nDelivery reference: steery-delivery:landing.ws-old".as_slice(),
                ),
            )
            .unwrap();

        // Also add a transcript + step DB error for `failure()` on a cold store.
        let err_id = "0199e2a0-2222-7000-8000-000000000014";
        let err_transcript = ws_root
            .join("brain")
            .join(err_id)
            .join(".system_generated/logs/transcript_full.jsonl");
        std::fs::create_dir_all(err_transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &err_transcript,
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-28T12:00:00Z","content":"<USER_REQUEST>fail</USER_REQUEST>"}"#.to_owned() + "\n",
        )
        .unwrap();
        let err_db_path = ws_root.join("conversations").join(format!("{err_id}.db"));
        let err_db = rusqlite::Connection::open(&err_db_path).unwrap();
        err_db
            .execute(
                "create table steps (idx integer primary key, step_type integer, step_payload blob)",
                [],
            )
            .unwrap();
        // Minimal ERROR_MESSAGE protobuf: field 24 -> field 3 -> field 1 = "rate limited", field 7 = 429.
        let msg = b"rate limited";
        let mut inner = vec![(1 << 3) | 2, msg.len() as u8];
        inner.extend_from_slice(msg);
        inner.extend_from_slice(&[7 << 3, 0xad, 0x03]);
        let mut step24 = vec![(3 << 3) | 2, inner.len() as u8];
        step24.extend_from_slice(&inner);
        let mut payload = vec![0xc2, 0x01, step24.len() as u8];
        payload.extend_from_slice(&step24);
        err_db
            .execute("insert into steps values (1, 17, ?1)", [&payload])
            .unwrap();
        drop(err_db);

        let cold_place = || Place {
            protocol: steery_sdk::PROTOCOLS[0],
            home: home.clone(),
            steery_config: config.clone(),
            root: host_root.clone(),
            store: Store::new(&host_root).with_workspaces(&config),
        };

        // 1. Cold `held` sees active driven lock in workspace state and unheld conversation after release.
        let lock_file = super::store::hold(&ws_root, id).unwrap();
        let held_active = held(
            &cold_place(),
            &Held {
                external_id: id.into(),
            },
        )
        .unwrap();
        assert!(
            matches!(
                held_active,
                HeldBy::Look(Looked { ref look })
                    if look.transcripts == vec![ws_root.canonicalize().unwrap().join("steery/running").join(format!("{id}.lock"))]
            ),
            "cold held must locate workspace-state lock, got: {held_active:?}"
        );
        drop(lock_file);
        let held_idle = held(
            &cold_place(),
            &Held {
                external_id: id.into(),
            },
        )
        .unwrap();
        assert!(
            matches!(
                held_idle,
                HeldBy::Holder(Holder::Nobody { ref proof })
                    if proof == "no process holds the conversation's presence or turn lock"
            ),
            "cold held on unheld workspace session must not report absent, got: {held_idle:?}"
        );

        // 2. Cold `idle` reads workspace-state transcript and settles Finished.
        let sampled = idle(
            &cold_place(),
            &Held {
                external_id: id.into(),
            },
        );
        assert_eq!(
            sampled.sample.as_ref().map(|s| s.state),
            Some(Execution::Finished),
            "cold idle must read workspace-state session"
        );

        // 3. Cold `mark` and `find` work for both transcript-backed and step-DB-only workspace sessions.
        let marked = mark(
            &cold_place(),
            &ReceiptMark {
                external_id: id.into(),
            },
        )
        .expect("cold mark on workspace-state transcript");
        assert_eq!(marked.mark, "1");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap()
            .write_all(
                b"{\"step_index\":2,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-28T12:00:20Z\",\"content\":\"<USER_REQUEST>next\\nDelivery reference: steery-delivery:landing.ws-1</USER_REQUEST>\"}\n",
            )
            .unwrap();
        let found = find(
            &cold_place(),
            &ReceiptFind {
                external_id: id.into(),
                mark: marked.mark,
                delivery: "landing.ws-1".into(),
            },
        )
        .expect("cold find on workspace-state transcript");
        assert!(found.found);

        let pruned_mark = mark(
            &cold_place(),
            &ReceiptMark {
                external_id: pruned_id.into(),
            },
        )
        .expect("cold mark on step-DB-only workspace session");
        assert_eq!(pruned_mark.mark, "steps:10");
        pruned_db
            .execute(
                "insert into steps (idx, step_type, step_payload) values (?1, ?2, ?3)",
                (
                    12_i64,
                    super::super::steps::USER_INPUT,
                    b"second\nDelivery reference: steery-delivery:landing.ws-2".as_slice(),
                ),
            )
            .unwrap();
        let pruned_found = find(
            &cold_place(),
            &ReceiptFind {
                external_id: pruned_id.into(),
                mark: pruned_mark.mark,
                delivery: "landing.ws-2".into(),
            },
        )
        .expect("cold find on step-DB-only workspace session");
        assert!(pruned_found.found);

        // 4. Cold `store::failure` and `hooks::read` (`PreInvocation` prompted) resolve workspace state.
        let failure = cold_place()
            .store
            .failure(err_id)
            .expect("cold failure must read workspace-state step DB");
        assert_eq!(failure.kind, FailureKind::RateLimit);

        let hook_moment = super::super::hooks::read(
            &cold_place().store,
            &[],
            HookRead {
                event: "PreInvocation".into(),
                document: format!(
                    r#"{{"conversationId":"{id}","invocationNum":0,"initialNumSteps":1,"lastUserInput":"hello ws"}}"#
                ),
                env: Default::default(),
            },
        )
        .unwrap()
        .moment
        .expect("cold PreInvocation hook on workspace-state session must emit prompt moment");
        assert_eq!(hook_moment.prompt.as_deref(), Some("hello ws"));

        drop(pruned_db);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn traversal_and_symlinks_fail_closed_across_receipt_held_idle_terminal_and_hooks() {
        use steery_sdk::wire::harness::HookRead;

        let base = std::env::temp_dir().join(format!(
            "agy-drive-traversal-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let host_root = super::super::root(&home);
        let config = base.join("config");
        let outside = base.join("outside");
        std::fs::create_dir_all(&host_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        // Create an external SQLite DB with a steps table containing a delivery marker
        // and a non-SQLite file to verify neither error leakage nor oracle behavior.
        let ext_db = outside.join("secret.db");
        let conn = rusqlite::Connection::open(&ext_db).unwrap();
        conn.execute(
            "create table steps (idx integer primary key, step_type integer, step_payload blob)",
            [],
        )
        .unwrap();
        conn.execute(
            "insert into steps values (9, 14, ?1)",
            [b"secret\nDelivery reference: steery-delivery:landing.secret-oracle".as_slice()],
        )
        .unwrap();
        drop(conn);

        let ext_stem = outside.join("secret").to_string_lossy().into_owned();
        let rel_traversal = "../../../../outside/secret";

        let place = Place {
            protocol: steery_sdk::PROTOCOLS[0],
            home: home.clone(),
            steery_config: config.clone(),
            root: host_root.clone(),
            store: Store::new(&host_root).with_workspaces(&config),
        };

        for bad in [ext_stem.as_str(), rel_traversal, "../secret", "-flag"] {
            let mark_err = mark(
                &place,
                &ReceiptMark {
                    external_id: bad.into(),
                },
            )
            .expect_err("traversing receipt/mark must refuse");
            assert!(
                matches!(
                    mark_err,
                    Error::Refused(ref outcome)
                        if outcome.word == steery_sdk::refusal::Word::Gone
                ),
                "expected Gone for `{bad}`, got: {mark_err:?}"
            );

            for mark_val in ["0", "steps:0", "steps:none"] {
                let find_err = find(
                    &place,
                    &ReceiptFind {
                        external_id: bad.into(),
                        mark: mark_val.into(),
                        delivery: "landing.secret-oracle".into(),
                    },
                )
                .expect_err("traversing receipt/find must refuse");
                assert!(
                    matches!(
                        find_err,
                        Error::Refused(ref outcome)
                            if outcome.word == steery_sdk::refusal::Word::Gone
                    ),
                    "expected Gone for `{bad}` with `{mark_val}`, got: {find_err:?}"
                );
            }

            let held_res = held(
                &place,
                &Held {
                    external_id: bad.into(),
                },
            )
            .expect("held on traversing id returns Nobody");
            assert!(matches!(
                held_res,
                HeldBy::Holder(Holder::Nobody { ref proof })
                    if proof == "Antigravity has no such conversation"
            ));

            assert!(
                idle(
                    &place,
                    &Held {
                        external_id: bad.into(),
                    },
                )
                .sample
                .is_none()
            );

            let term_err = terminal(
                &place,
                &Terminal {
                    external_id: bad.into(),
                    cwd: home.clone(),
                    holder: None,
                },
            )
            .expect_err("traversing terminal must refuse");
            assert!(matches!(
                term_err,
                Error::Refused(ref outcome)
                    if outcome.word == steery_sdk::refusal::Word::Gone
            ));

            // Hooks (`PreInvocation` and turn `ended`) must ignore traversing IDs.
            let hook = super::super::hooks::read(
                &place.store,
                &[],
                HookRead {
                    event: "PreInvocation".into(),
                    document: serde_json::json!({
                        "conversationId": bad,
                        "invocationNum": 0,
                        "initialNumSteps": 1,
                        "lastUserInput": "probe"
                    })
                    .to_string(),
                    env: Default::default(),
                },
            )
            .unwrap();
            assert!(hook.moment.is_none());

            let turn_hook = super::super::hooks::turn(
                &place.store,
                HookRead {
                    event: crate::turn::hooks::ENDED.into(),
                    document: serde_json::json!({
                        "sessionId": bad,
                        "error": "boom"
                    })
                    .to_string(),
                    env: Default::default(),
                },
            )
            .unwrap();
            assert!(turn_hook.moment.is_none());
        }

        // Symlinked step DB under valid UUID must also return Gone on mark/find and Nobody on held.
        #[cfg(unix)]
        {
            let sym_id = "0199e2a0-5555-7000-8000-000000000001";
            std::fs::create_dir_all(host_root.join("conversations")).unwrap();
            std::os::unix::fs::symlink(
                &ext_db,
                host_root.join("conversations").join(format!("{sym_id}.db")),
            )
            .unwrap();
            let sym_mark = mark(
                &place,
                &ReceiptMark {
                    external_id: sym_id.into(),
                },
            )
            .expect_err("symlinked step db must refuse mark");
            assert!(matches!(
                sym_mark,
                Error::Refused(ref outcome)
                    if outcome.word == steery_sdk::refusal::Word::Gone
            ));
            let sym_find = find(
                &place,
                &ReceiptFind {
                    external_id: sym_id.into(),
                    mark: "steps:0".into(),
                    delivery: "landing.secret-oracle".into(),
                },
            )
            .expect_err("symlinked step db must refuse find");
            assert!(matches!(
                sym_find,
                Error::Refused(ref outcome)
                    if outcome.word == steery_sdk::refusal::Word::Gone
            ));
            let sym_held = held(
                &place,
                &Held {
                    external_id: sym_id.into(),
                },
            )
            .unwrap();
            assert!(matches!(
                sym_held,
                HeldBy::Holder(Holder::Nobody { ref proof })
                    if proof == "Antigravity has no such conversation"
            ));
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
