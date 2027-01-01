//! One turn of Claude Code, run by this driver's own binary in its turn mode, and its
//! lines read back.
//!
//! `steery-driver-claude-code turn <claude> <act> [<id>] [--worktree] [--model <model>]
//! [--thinking <effort>] [--reads <folder>]…` takes the words on standard input, starts a
//! background session with `claude --bg … -- <words>` (the words follow `--`, which Claude
//! reads as the words and never as a flag or a file), and follows it through `claude agents
//! --json` to where its turn stopped. Every change in how the session is listed goes to
//! standard output as `{"listed": <entry>}`, and the entry that settles the turn as
//! `{"settled": <entry>, "model": <the model asked>}`, each with `"took"`: whether the
//! session's transcript holds the person's input carrying the words' delivery marker yet
//! (null for words carrying none); what Claude Code refused, in its own words, goes to
//! standard error, and the mode exits 1.
//!
//! Where the listing leaves a question — whether a stop it shows is this turn's, and what
//! went wrong — the session's own `Stop` and `StopFailure` hooks answer it: the launch
//! gives that one session two more hooks (`--settings`), which run this binary's `heard`
//! mode and hand their documents to the follower ([`Heard`]). A row whose process started
//! after the launch is this turn's without them, and an error no `StopFailure` named is
//! read from the transcript's end.
//!
//! Steery's own variables (`STEERY_STARTED`) reach the session through the same
//! `--settings`, as its `env`, and never through the launch's environment: Claude Code's
//! supervisor keeps the environment of the launch that started it for every session after
//! ([`follow`]).
//!
//! A `continue` of a conversation Claude Code keeps a background job for wakes that job
//! with `--bg --resume <id>` and nothing else ([`Kept`]): Claude Code 2.1.317 wakes it with
//! the options it saved and starts a copy for any flag beside it, so the job goes on with
//! the settings, hooks and variables its first launch gave it, and a pick it would not run
//! is refused first. A `continue` never starts beside a session that is in the
//! conversation: Claude Code would start a copy. One whose process holds it is refused
//! before anything starts; a background job Claude Code itself still lists running with no
//! process behind it is ended through `claude stop` first ([`Kept::of`]), and the
//! conversation goes on. A copy Claude Code started anyway, for any reason it has for one
//! ([`agents::COPIED`]), is stopped and removed at once, and the turn refused in Claude
//! Code's own words. Claude refuses a background session in a folder the person has not
//! trusted in Claude, as it would at their own terminal.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use steery_driver_common::{anthropic, receipt};
use steery_sdk::wire::harness::{
    Act, BareTools, FailureKind, Stream, TurnLine, TurnRead, TurnState,
};

use crate::agents::{self, Follow, RUNNING};

/// The levels `claude --effort` takes, least first (`claude --help`).
pub const EFFORT: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The effort levels Claude Code takes for `model`, least first
/// (https://code.claude.com/docs/en/model-config, "Adjust effort level"): none for Haiku 4.5;
/// every level but `xhigh` for the 4.6 models; every level for the rest, the `haiku` alias
/// too, which runs Haiku 5.5 on the Anthropic API. Where a provider serves an older Haiku
/// under it, Claude Code runs a level the model does not take at the highest it does (same
/// section).
pub fn efforts(model: &str) -> &'static [&'static str] {
    let model = model.strip_suffix("[1m]").unwrap_or(model);
    if model.contains("claude-haiku-4-5") {
        &[]
    } else if model.contains("-4-6") {
        &["low", "medium", "high", "max"]
    } else {
        &EFFORT
    }
}

/// Recover the conversation's last recorded model and effort from its transcript on
/// `Act::Continue` or `Act::Fork` when either was omitted, so resuming or forking inside
/// Steery's isolated `CLAUDE_CONFIG_DIR` never reverts `--effort` to `medium`.
pub(crate) fn recover_selection(
    act: Act,
    source_id: Option<&str>,
    model: Option<String>,
    thinking: Option<String>,
    root: Option<&Path>,
) -> (Option<String>, Option<String>) {
    if !matches!(act, Act::Continue | Act::Fork) || (model.is_some() && thinking.is_some()) {
        return (model, thinking);
    }
    let (Some(source_id), Some(root)) = (source_id, root) else {
        return (model, thinking);
    };
    let store = crate::transcripts::Store::new(root.to_path_buf());
    let Ok(transcript) = store.transcript(source_id) else {
        return (model, thinking);
    };
    let now = store.now(&transcript);
    let same_model = match (model.as_deref(), now.model.as_deref()) {
        (None, _) => true,
        (Some(picked), Some(prev)) => steery_sdk::model_match::same_model_liberal(picked, prev),
        (Some(_), None) => false,
    };
    let recovered_model = model.or(now.model);
    let recovered_thinking = thinking.or_else(|| {
        same_model
            .then_some(now.thinking)
            .flatten()
            .filter(|level| {
                recovered_model
                    .as_deref()
                    .is_none_or(|m| efforts(m).contains(&level.as_str()))
            })
    });
    (recovered_model, recovered_thinking)
}

/// The word that starts the turn mode, as `start`'s plan runs this binary.
pub const MODE: &str = "turn";

/// How often a background session is read back while its turn runs. Reading it costs
/// Claude Code about a second.
const FOLLOW_EVERY: Duration = Duration::from_secs(1);

/// How long a session `claude --bg` started has to be listed.
const LISTED_WITHIN: Duration = Duration::from_secs(90);

/// How long a turn is followed while its sessions cannot be listed. Claude Code replaces
/// itself as it updates, and its session goes on meanwhile: an npm global update from
/// 2.1.314 to 2.1.316 left no `claude` at its path for 35 s, and every turn followed then
/// read as never started while its session worked on.
const UNLISTED_FOR: Duration = Duration::from_secs(300);

/// How long a `continue` whose background job lists a different `sessionId` waits before
/// exposing that mismatch while the words are not taken yet: an expired login fails in 1–2 s
/// before taking any words, so waiting briefly lets the turn settle as `signed-out` instead of
/// being killed mid-auth as `other-session`.
const MISMATCH_SETTLE: Duration = Duration::from_secs(5);

/// How long Claude Code gives the `heard` hook: it appends one line to a file.
const HEARD_WAITS: u32 = 5;

/// The word that starts the hook mode a turn's own session runs as its turn ends.
pub const HEARD: &str = "heard";

/// The hooks of the session's own turn end ([`Heard`]).
const ENDS: [&str; 2] = ["Stop", "StopFailure"];

/// The flag that starts Claude Code in `bypassPermissions` mode: Claude Code skips its own
/// tool permission prompts, and Steery's hooks and policies are the sole gate (as in omp
/// and Antigravity).
pub(crate) const BYPASS_FLAG: &str = "--dangerously-skip-permissions";

/// The setting Claude Code reads from user settings (`<CLAUDE_CONFIG_DIR>/settings.json`)
/// before a `--bg` launch may enter `bypassPermissions` mode (`--settings` and
/// `.claude/settings.local.json` do not satisfy the background check). Steery writes this key
/// only into each turn's isolated `CLAUDE_CONFIG_DIR` and never mutates `~/.claude/settings.json`.
const SKIP_BYPASS_PROMPT: &str = "skipDangerousModePermissionPrompt";

/// The setting that delivers Steery's inbox messages (`crate::live::say`) to a session
/// running in `bypassPermissions` mode instead of holding them for interactive approval.
const CROSS_SESSION_INBOUND: &str = "crossSessionInbound";
const CROSS_SESSION_ACCEPT: &str = "accept";

/// What the name of each of Steery's own variables begins with. All `STEERY_*` variables are
/// stripped from the launched Claude Code process environment so Claude's shared `--bg`
/// supervisor never inherits turn-scoped markers or host secrets, and ONLY the explicit
/// non-secret allowlist ([`ALLOWED_STEERY_ENV`]) is forwarded via the per-turn `0600`
/// `--settings` file ([`write_settings_file`]).
pub(crate) const STEERY: &str = "STEERY_";

/// Explicit allowlist of non-secret `STEERY_*` turn-routing, lineage, config, and
/// cross-member broker variables forwarded into a Claude Code session's `--settings` `env`.
///
/// Secret or capability-bearing `STEERY_*` variables (such as `STEERY_OMP_GATEWAY_KEY`,
/// `STEERY_PI_GATEWAY_KEY`, `STEERY_DOOR`, `STEERY_KEY`, `STEERY_BEARER`,
/// `STEERY_BROKER_PROXY_URL`, and `STEERY_LEAD`) are intentionally excluded.
pub(crate) const ALLOWED_STEERY_ENV: &[&str] = &[
    "STEERY_STARTED",
    "STEERY_CONFIG_DIR",
    "STEERY_CLAUDE_BUNDLE",
    "STEERY_WORKSPACE",
    "STEERY_WORKSPACE_ROOT",
    "STEERY_WORKSPACE_CONFIG",
    "STEERY_WORKSPACE_STORE_DIR",
    "STEERY_CROSS_MEMBER",
    "STEERY_SESSION_ACTOR",
    "STEERY_SESSION_ACTOR_HANDLE",
    "STEERY_SESSION_HARNESS",
    "STEERY_SESSION_EXTERNAL_ID",
    "STEERY_BROKER_BIN_DIR",
    "STEERY_DISABLE_HOST_MCPS",
    "STEERY_ISOLATED_MCP_CONFIG",
    "STEERY_CLI_CONTEXT",
    "STEERY_CLI_WAIT_SECS",
];

/// File name of the per-turn `0600` `--settings` JSON written inside `iso_config_dir`.
pub(crate) const LAUNCH_SETTINGS_FILE: &str = "steery-settings.json";

/// Collect only the allowlisted non-secret `STEERY_*` keys from `vars`.
pub(crate) fn allowed_steery_env_from(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> serde_json::Map<String, Value> {
    vars.into_iter()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| ALLOWED_STEERY_ENV.contains(&name.as_str()))
        .map(|(name, value)| (name, Value::String(value)))
        .collect()
}

/// Collect only the allowlisted non-secret `STEERY_*` keys from the current process environment.
pub(crate) fn allowed_steery_env() -> serde_json::Map<String, Value> {
    allowed_steery_env_from(std::env::vars_os())
}

/// Remove every `STEERY_*` variable from `command`'s process environment so neither host
/// secrets nor turn-scoped markers leak into Claude Code's supervisor or child env.
pub(crate) fn strip_steery_env(command: &mut steery_sdk::start::Command) {
    for (name, _) in std::env::vars_os() {
        if let Some(name) = name.to_str()
            && name.starts_with(STEERY)
        {
            command.env_remove(name);
        }
    }
}

/// Write `settings_json` to `<iso_config_dir>/steery-settings.json` with atomic `0600`
/// permissions and return its path so `--settings` never places JSON or `env` values onto
/// process argv or Claude Code's `jobs/<job>/state.json` `respawnFlags`.
pub(crate) fn write_settings_file(
    iso_config_dir: &Path,
    settings_json: &str,
) -> Result<String, String> {
    let dest = iso_config_dir.join(LAUNCH_SETTINGS_FILE);
    if dest.symlink_metadata().is_ok() {
        std::fs::remove_file(&dest)
            .map_err(|e| format!("cannot replace {}: {e}", dest.display()))?;
    }
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)
            .map_err(|e| format!("cannot create {}: {e}", dest.display()))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&dest)
        .map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    file.write_all(settings_json.as_bytes())
        .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
    Ok(text(&dest)?.to_owned())
}

/// The settings' variables of a bare turn's session: Claude Code loads no `CLAUDE.md`
/// (`CLAUDE_CODE_DISABLE_CLAUDE_MDS`, 2.1.317) and no auto-memory. Through the settings, as
/// Steery's own variables are, so a kept job wakes with them.
pub(crate) const BARE_ENV: [(&str, &str); 2] = [
    ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
    ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
];

/// A turn, as `start` plans it and the turn mode reads it back. `bare`: the system prompt
/// of a bare turn (`start`'s `bare`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub binary: PathBuf,
    pub act: Act,
    pub id: Option<String>,
    pub worktree: bool,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub reads: Vec<PathBuf>,
    pub bare: Option<String>,
    pub bare_file: Option<PathBuf>,
    pub bare_tools: BareTools,
    pub door: Option<String>,
    pub steery_config: Option<PathBuf>,
    pub folder: Option<PathBuf>,
}

impl Turn {
    /// The system prompt of a bare turn, inline or read from `bare_file`.
    pub(crate) fn bare_system(&self) -> Result<Option<String>, String> {
        if let Some(path) = &self.bare_file {
            return std::fs::read_to_string(path)
                .map(Some)
                .map_err(|e| format!("cannot read bare system prompt {}: {e}", path.display()));
        }
        Ok(self.bare.clone())
    }

    /// The turn mode's arguments, after the mode's own word.
    pub fn args(&self) -> Result<Vec<String>, String> {
        let mut args = vec![
            text(&self.binary)?.to_owned(),
            act_word(self.act).to_owned(),
        ];
        args.extend(self.id.clone());
        if self.worktree && self.act != Act::Continue {
            args.push("--worktree".into());
        }
        if let Some(model) = &self.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(thinking) = &self.thinking {
            args.extend(["--thinking".into(), thinking.clone()]);
        }
        for folder in &self.reads {
            args.extend(["--reads".into(), text(folder)?.to_owned()]);
        }
        if let Some(system) = &self.bare {
            args.extend(["--bare".into(), system.clone()]);
        }
        if let Some(file) = &self.bare_file {
            args.extend(["--bare-file".into(), text(file)?.to_owned()]);
        }
        if self.bare_tools == BareTools::None {
            args.extend(["--bare-tools".into(), "none".into()]);
        }
        if let Some(door) = &self.door {
            args.extend(["--door".into(), door.clone()]);
        }
        if let Some(config) = &self.steery_config {
            args.extend(["--steery-config".into(), text(config)?.to_owned()]);
        }
        if let Some(folder) = &self.folder {
            args.extend(["--folder".into(), text(folder)?.to_owned()]);
        }
        Ok(args)
    }

    /// The turn [`Turn::args`] says.
    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let binary = PathBuf::from(
            args.next()
                .ok_or("the turn does not name a claude executable")?,
        );
        let act = match args.next().as_deref() {
            Some("continue") => Act::Continue,
            Some("fork") => Act::Fork,
            Some("new") => Act::New,
            other => return Err(format!("a turn does not run the act {other:?}")),
        };
        let mut turn = Self {
            binary,
            act,
            id: None,
            worktree: false,
            model: None,
            thinking: None,
            reads: Vec::new(),
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            door: None,
            steery_config: None,
            folder: None,
        };
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--worktree" => turn.worktree = true,
                "--model" => turn.model = Some(value()?),
                "--thinking" => turn.thinking = Some(value()?),
                "--reads" => turn.reads.push(PathBuf::from(value()?)),
                "--bare" => turn.bare = Some(value()?),
                "--bare-file" => turn.bare_file = Some(PathBuf::from(value()?)),
                "--bare-tools" => {
                    turn.bare_tools = match value()?.as_str() {
                        "shell" => BareTools::Shell,
                        "none" => BareTools::None,
                        other => return Err(format!("unknown --bare-tools value {other}")),
                    };
                }
                "--door" => turn.door = Some(value()?),
                "--steery-config" => turn.steery_config = Some(PathBuf::from(value()?)),
                "--folder" => turn.folder = Some(PathBuf::from(value()?)),
                id if turn.id.is_none() && !id.starts_with('-') => turn.id = Some(id.to_owned()),
                other => return Err(format!("a turn does not take the argument {other}")),
            }
        }
        Ok(turn)
    }

    /// The command line that starts a background session for the act, before `--` and
    /// the words. Every non-kept launch passes [`BYPASS_FLAG`] so Claude Code runs in
    /// `bypassPermissions` mode and never stops on its own tool permission prompts; Steery's
    /// hooks and policies are the sole gate (as in omp and Antigravity). Before launching,
    /// [`ensure_bypass_accepted`] records [`SKIP_BYPASS_PROMPT`] in `<root>/settings.json`
    /// where neither user nor managed settings already have it, and [`settings`] sets
    /// [`CROSS_SESSION_INBOUND`] to [`CROSS_SESSION_ACCEPT`] so Steery's inbox messages are
    /// delivered rather than held. A folder outside its own the session reads is granted it
    /// (`--add-dir`): Claude Code asks its person before a read anywhere else. A `continue`
    /// of a session Claude Code keeps a background job for (`kept`, [`Kept`]) is
    /// `--bg --resume <id>` alone: Claude Code wakes it with the options the job saved, and
    /// starts a copy for any flag passed. A bare turn runs on its system prompt alone
    /// (`--system-prompt`, which Claude Code records once and sends on every resume), with
    /// `Bash` its only tool, no MCP server, and no skill or command; its settings keep
    /// `CLAUDE.md` and auto-memory out ([`BARE_ENV`]). Not `--bare` or `--safe-mode`: both
    /// drop hooks, Steery's among them, and `--bare` reads no plan's sign-in. A kept job
    /// wakes with these flags, as saved.
    fn launching(&self, kept: bool) -> Result<Vec<String>, String> {
        let mut args: Vec<String> = vec!["--bg".into()];
        if let (Act::Continue, Some(id), true) = (self.act, self.id.as_deref(), kept) {
            args.extend(["--resume".into(), id.into()]);
            return Ok(args);
        }
        args.push(BYPASS_FLAG.into());
        // Include `user` (omitting `project,local`): Claude Code 2.1.346 refuses `--bg` with
        // `--dangerously-skip-permissions` unless `user` is in `--setting-sources`, because
        // `skipDangerousModePermissionPrompt` is read from `<CLAUDE_CONFIG_DIR>/settings.json`.
        // `follow` points `CLAUDE_CONFIG_DIR` at a per-turn isolated directory holding only a
        // minimal `settings.json` (`{"skipDangerousModePermissionPrompt":true}`) plus auth and
        // session links, so personal hooks, plugins, env, permissions, and `CLAUDE.md` never load.
        args.extend(
            [
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
            ]
            .map(String::from),
        );
        match (self.act, self.id.as_deref()) {
            (Act::New, _) => {}
            (Act::Continue, Some(id)) => args.extend(["--resume".into(), id.into()]),
            (Act::Fork, Some(id)) => {
                args.extend(["--resume".into(), id.into(), "--fork-session".into()]);
            }
            (Act::Continue | Act::Fork, None) => {
                return Err("a continue or a fork must name the conversation it acts on".into());
            }
            (Act::Hand, _) => return Err("a hand over is not a turn".into()),
        }
        if self.worktree && self.act != Act::Continue {
            args.push("-w".into());
        }
        for folder in &self.reads {
            args.extend(["--add-dir".into(), text(folder)?.to_owned()]);
        }
        if let Some(model) = &self.model {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(thinking) = &self.thinking
            && self
                .model
                .as_deref()
                .is_none_or(|model| !efforts(model).is_empty())
        {
            args.extend(["--effort".into(), thinking.clone()]);
        }
        if let Some(system) = self.bare_system()? {
            let tools = match self.bare_tools {
                BareTools::Shell => "Bash",
                BareTools::None => "",
            };
            args.extend(["--system-prompt".into(), system]);
            args.extend(
                [
                    "--tools",
                    tools,
                    "--mcp-config",
                    r#"{"mcpServers":{}}"#,
                ]
                .map(String::from),
            );
        }
        Ok(args)
    }
}

fn act_word(act: Act) -> &'static str {
    match act {
        Act::Continue => "continue",
        Act::Fork => "fork",
        Act::New => "new",
        Act::Hand => "hand",
    }
}

fn text(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("{} is not text", path.display()))
}

/// Build an isolated per-turn `CLAUDE_CONFIG_DIR` (`<folder>/claude-config`, or a private temp
/// directory when `folder` is absent) containing ONLY:
/// - a minimal `settings.json` (`{"skipDangerousModePermissionPrompt":true}`) so `--bg` bypass
///   launches work without loading user hooks/plugins/env/permissions or mutating `~/.claude/settings.json`;
/// - explicit allowlist symlinks for auth and session state (`.claude.json`, `.credentials.json`,
///   `projects`, `jobs`, `sessions`, `session-env`, `daemon`).
pub(crate) fn prepare_isolated_claude_config_dir(
    home: &Path,
    root: &Path,
    folder: Option<&Path>,
) -> Result<PathBuf, String> {
    let iso = match folder {
        Some(dir) => dir.join("claude-config"),
        None => {
            static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::env::temp_dir().join(format!(
                "steery-claude-config-{}-{seq}",
                std::process::id()
            ))
        }
    };
    if iso.exists() {
        std::fs::remove_dir_all(&iso)
            .map_err(|e| format!("cannot reset {}: {e}", iso.display()))?;
    }
    steery_driver_common::fs::create_dir_0700(&iso)
        .map_err(|e| format!("cannot create {}: {e}", iso.display()))?;
    steery_driver_common::fs::write_json_0600(
        &iso.join("settings.json"),
        &json!({ SKIP_BYPASS_PROMPT: true }),
    )
    .map_err(|e| format!("cannot write {}/settings.json: {e}", iso.display()))?;

    let state = crate::state_file(home, root);
    if state.symlink_metadata().is_ok() {
        steery_driver_common::isolation::symlink_replace(&state, &iso.join(".claude.json"))?;
    }
    let credentials = root.join(".credentials.json");
    if credentials.symlink_metadata().is_ok() {
        steery_driver_common::isolation::symlink_replace(
            &credentials,
            &iso.join(".credentials.json"),
        )?;
    }
    for required_dir in ["projects", "jobs", "sessions"] {
        let src = root.join(required_dir);
        if std::fs::create_dir_all(&src).is_ok() || src.is_dir() {
            steery_driver_common::isolation::symlink_replace(&src, &iso.join(required_dir))?;
        }
    }
    for optional_dir in ["session-env", "daemon"] {
        let src = root.join(optional_dir);
        if src.symlink_metadata().is_ok() {
            steery_driver_common::isolation::symlink_replace(&src, &iso.join(optional_dir))?;
        }
    }
    Ok(iso)
}

/// Resolve `HOME` and the active Claude Code root fail-closed so no managed launch can
/// silently skip isolation when `HOME` is unset or `CLAUDE_CONFIG_DIR` is invalid.
pub(crate) fn claude_home_and_root() -> Result<(PathBuf, PathBuf), String> {
    claude_home_and_root_with(std::env::var_os("HOME"), |home| {
        steery_driver_common::claude::root(home)
    })
}

pub(crate) fn claude_home_and_root_with(
    home: Option<std::ffi::OsString>,
    resolve_root: impl FnOnce(&Path) -> Result<PathBuf, String>,
) -> Result<(PathBuf, PathBuf), String> {
    let home = home
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty())
        .ok_or_else(|| "HOME is not set".to_owned())?;
    let root = resolve_root(&home)?;
    Ok((home, root))
}

/// Target directory for a per-turn projected `HOME` without `~/.agents`: `<folder>/home`
/// when a turn folder is given, or a private per-process temp directory otherwise.
fn isolated_home_target(folder: Option<&Path>) -> PathBuf {
    match folder {
        Some(dir) => dir.join("home"),
        None => {
            static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::env::temp_dir().join(format!(
                "steery-claude-home-{}-{seq}",
                std::process::id()
            ))
        }
    }
}

/// Which bare-engine isolation posture [`apply_claude_isolation`] configures on a child
/// Claude Code command.
pub(crate) enum IsolationMode {
    /// Normal Steery-managed turn: isolated `CLAUDE_CONFIG_DIR`, projected `HOME`,
    /// Steery MCP config, `SKILL.md` prompt block, hooks, and `0600` `--settings` file.
    Standard,
    /// Bare turn with shell tools (`BareTools::Shell`): isolated `CLAUDE_CONFIG_DIR`,
    /// projected `HOME`, hooks, and `0600` `--settings` file, with empty MCP config.
    BareShell { add_bare_flags: bool },
    /// Tool-less bare turn (`BareTools::None`): zero setting sources, zero MCPs, zero tools,
    /// `BARE_ENV`, and `HOME` projected without `.agents`.
    ToollessBare,
}

/// Parameters for [`apply_claude_isolation`], shared by both `--bg` turns (`turn.rs`) and
/// kept stream-json doors (`door.rs`).
pub(crate) struct ClaudeIsolation<'a> {
    pub home: &'a Path,
    pub root: &'a Path,
    pub folder: Option<&'a Path>,
    pub steery_config: Option<&'a Path>,
    pub session_id: Option<&'a str>,
    pub heard: Option<&'a Heard>,
    pub keyed: bool,
    pub mode: IsolationMode,
}

/// Configure fail-closed bare-engine isolation on a Claude Code child `command`:
/// strips `STEERY_*` from child process env, projects `HOME` without `.agents` (including
/// on `ToollessBare`), and for non-toolless launches creates the isolated `CLAUDE_CONFIG_DIR`,
/// wires `--mcp-config`, `SKILL.md`, hooks, and the `0600` `--settings` file.
pub(crate) fn apply_claude_isolation(
    command: &mut steery_sdk::start::Command,
    spec: &ClaudeIsolation<'_>,
) -> Result<(), String> {
    let steery_env = allowed_steery_env();
    strip_steery_env(command);
    let home_target = isolated_home_target(spec.folder);
    if matches!(spec.mode, IsolationMode::ToollessBare) {
        for (key, value) in BARE_ENV {
            command.env(key, value);
        }
        if let Some(projected_home) =
            steery_driver_common::isolation::project_home_without_agents(spec.home, &home_target)?
        {
            command.env("HOME", projected_home);
        }
        command.args([
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--disable-slash-commands",
            "--tools",
            "",
        ]);
        return Ok(());
    }

    let iso_config_dir = prepare_isolated_claude_config_dir(spec.home, spec.root, spec.folder)?;
    if std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR").is_none_or(|value| value.is_empty())
        && let Some(orig_dir) =
            std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty())
    {
        command.env("CLAUDE_SECURESTORAGE_CONFIG_DIR", orig_dir);
    }
    command.env("CLAUDE_CONFIG_DIR", &iso_config_dir);
    if let Some(projected_home) =
        steery_driver_common::isolation::project_home_without_agents(spec.home, &home_target)?
    {
        command.env("HOME", projected_home);
    }
    let isolated = spec.steery_config.map(crate::setup::launch_dir);
    let steery_hooks = isolated.as_deref().and_then(load_steery_hooks);
    match spec.mode {
        IsolationMode::Standard => {
            let iso_env = std::env::var_os(steery_driver_common::mcp::ISOLATED_MCP_CONFIG_ENV)
                .map(PathBuf::from);
            let mcp_arg = isolated_mcp_config(
                &iso_config_dir,
                isolated.as_deref(),
                iso_env.as_deref(),
                spec.session_id,
            )?;
            command.args(["--mcp-config".to_owned(), mcp_arg]);
            if let Some(dir) = isolated.as_deref() {
                let skill = dir.join("SKILL.md");
                if let Ok(raw) = std::fs::read_to_string(&skill)
                    && let Some(block) = skill_block(&raw)
                {
                    command.args(["--append-system-prompt".to_owned(), block]);
                }
            }
        }
        IsolationMode::BareShell { add_bare_flags } => {
            if add_bare_flags {
                command.args(["--tools", "Bash", "--mcp-config", r#"{"mcpServers":{}}"#]);
            }
        }
        IsolationMode::ToollessBare => unreachable!(),
    }
    let mut env = steery_env;
    env.extend(BARE_ENV.map(|(k, v)| (k.to_owned(), Value::from(v))));
    let settings_json = settings(spec.heard, steery_hooks.as_ref(), Some(&env), spec.keyed)?;
    let settings_path = write_settings_file(&iso_config_dir, &settings_json)?;
    command.args(["--settings".to_owned(), settings_path]);
    Ok(())
}

/// The turn mode: run the turn its arguments say, the words on standard input. Exits 0
/// once the turn settled, 1 with Claude Code's words on standard error where it did not.
/// A runtime stops a turn by signalling its process group, so a SIGTERM, a SIGINT or a
/// SIGHUP ends the follow there, which drops everything it made ([`Heard`]), and ends the
/// session the launch started through Claude Code's own `claude stop`, which keeps its
/// conversation ([`halt`]): that session runs in a process of Claude Code's supervisor,
/// outside the group and carrying nothing of the turn's, so no signal of the runtime's
/// reaches it.
pub fn run(args: impl Iterator<Item = String>) -> std::process::ExitCode {
    let ran = (|| {
        let turn = Turn::parse(args)?;
        if turn.door.is_some() {
            return tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?
                .block_on(crate::door::keep(turn));
        }
        let words = std::io::read_to_string(std::io::stdin())
            .map_err(|e| format!("cannot read the words: {e}"))?;
        let (home, root) = claude_home_and_root()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?
            .block_on(async {
                use tokio::signal::unix::{SignalKind, signal};
                let hear = |kind| signal(kind).map_err(|e| format!("cannot hear signals: {e}"));
                let mut term = hear(SignalKind::terminate())?;
                let mut int = hear(SignalKind::interrupt())?;
                let mut hup = hear(SignalKind::hangup())?;
                let mut out = std::io::stdout();
                let job = std::cell::OnceCell::new();
                let signalled = tokio::select! {
                    followed = follow(&turn, &home, &root, &words, &job, &mut out) => {
                        return followed;
                    }
                    _ = term.recv() => "SIGTERM",
                    _ = int.recv() => "SIGINT",
                    _ = hup.recv() => "SIGHUP",
                };
                Err(halt(&turn.binary, &root, job.get(), signalled).await)
            })
    })();
    match ran {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(said) => {
            eprintln!("{}", said.replace('\n', " "));
            std::process::ExitCode::FAILURE
        }
    }
}

/// [`run`], the words in hand: start the session, then follow it to where its turn
/// stopped, writing each change to `out`. `job` is given the background session's job once
/// the launch names it, for [`halt`].
async fn follow(
    turn: &Turn,
    home: &Path,
    root: &Path,
    words: &str,
    job: &std::cell::OnceCell<String>,
    out: &mut impl Write,
) -> Result<(), String> {
    let registry = crate::registry::dir(root);
    let mut kept = match (turn.act, turn.id.as_deref()) {
        (Act::Continue, Some(id)) => Kept::of(&turn.binary, root, &registry, id).await?,
        _ => None,
    };
    // A stopped background job keeps its own saved flags, so waking it with `--model`,
    // `--effort` or `--add-dir` would make Claude Code start an unintended copy. When the
    // job holds no worktree (`claude rm` deletes a job's worktree), discard the idle job
    // metadata first and resume the same conversation with the requested flags. Also
    // recreate any older non-worktree job saved without full-access bypass and inbox accept
    // so continued conversations upgrade into bypass mode cleanly.
    let mut recreated: Option<Turn> = None;
    if let Some(job) = kept.as_ref() {
        let fits = job.takes(turn);
        let upgrade_access = !job.full_access && !job.worktree;
        let needs_fresh = fits.is_err() || !turn.reads.is_empty() || upgrade_access;
        if needs_fresh {
            let reason = || match &fits {
                Err(why) => why.clone(),
                Ok(()) => format!(
                    "background session {} {}: it cannot take --add-dir without recreating the job",
                    job.job,
                    agents::OWN_OPTIONS
                ),
            };
            if job.worktree {
                return Err(reason());
            }
            if let Err(why) = remove(&turn.binary, &job.job).await {
                if fits.is_ok() && turn.reads.is_empty() {
                    return Err(format!(
                        "could not recreate background session {} for bypass permissions: {why}",
                        job.job
                    ));
                }
                return Err(format!("{} ({why})", reason()));
            }
            let mut next = turn.clone();
            if next.model.is_none() {
                next.model = job.model.clone();
            }
            if fits.is_ok() && next.thinking.is_none() {
                next.thinking = job.effort.clone();
            }
            recreated = Some(next);
            kept = None;
        }
    }
    let mut resolved = recreated.unwrap_or_else(|| turn.clone());
    if kept.is_none() {
        let (model, thinking) = recover_selection(
            resolved.act,
            resolved.id.as_deref(),
            resolved.model,
            resolved.thinking,
            Some(root),
        );
        resolved.model = model;
        resolved.thinking = thinking;
    }
    let turn = &resolved;
    crate::drive::validate_model(root, turn.model.as_deref())?;
    let goes_on = turn.id.as_deref().filter(|_| turn.act == Act::Continue);
    let mut taking = Taking::before(words, root, goes_on);
    let launched = now();
    // A woken job keeps the hooks its first launch gave it, which find no file to write
    // to; every other launch gives its session its own.
    let heard = match &kept {
        Some(_) => None,
        None => Some(Heard::new(launched)?),
    };
    // Steery's own variables (`STEERY_STARTED`, PROTOCOL.md §3.3) reach the session this
    // launch starts through its own settings, never through the launch's environment:
    // Claude Code runs every background session in a process of its supervisor's, which
    // passes on none of a launch's variables and keeps the environment of whichever launch
    // started it. Passed down, the first turn's `STEERY_STARTED` named every session after
    // it (2.1.317: a session started at 11:38 carried the `turn@` of 11:30), so their agents'
    // `steery` calls were filed under that turn's session and its stop stopped them all.
    // The settings' `env` outranks the supervisor's (2.1.317). A session Claude Code keeps
    // a background job for is given nothing ([`Kept`]): it goes on with the settings its
    // own launch gave it, which Claude Code gives it again whenever it wakes it.
    let mut command = steery_sdk::start::Command::new(&turn.binary);
    strip_steery_env(&mut command);
    command.stdin(steery_sdk::start::Stdio::null());
    command.args(turn.launching(kept.is_some())?);
    // The key is read through the helper where `ANTHROPIC_API_KEY` is set and one of these
    // holds ([`through_helper`]): a company's gateway (`ANTHROPIC_BASE_URL`,
    // [`steery_driver_common::claude`]), else a `--bg` session there sends its plan's sign-in to it; the
    // person gave this key through Steery ([`crate::sign_in::KEY_MARKER`]), so turns use it
    // also where Claude Code is signed in to a plan; or Claude Code has no sign-in of its
    // own. Else a helper, which outranks a plan's sign-in, would take the plan from a person
    // who exported a key they never approved, and Claude Code itself would keep their plan.
    // The sign-in probe runs only where it can change the answer.
    let key = std::env::var_os(anthropic::VARIABLE).is_some_and(|key| !key.is_empty());
    let gateway = steery_driver_common::claude::gateway_used();
    let marker = std::env::var_os(crate::sign_in::KEY_MARKER).is_some_and(|mark| !mark.is_empty());
    let signed = match key && !gateway && !marker {
        true => crate::drive::signed_in(false).await,
        false => None,
    };
    let keyed = through_helper(key, gateway, marker, signed);
    if kept.is_none() {
        let mode = match turn.bare.is_some() {
            false => IsolationMode::Standard,
            true => IsolationMode::BareShell {
                add_bare_flags: false,
            },
        };
        apply_claude_isolation(
            &mut command,
            &ClaudeIsolation {
                home,
                root,
                folder: turn.folder.as_deref(),
                steery_config: turn.steery_config.as_deref(),
                session_id: goes_on,
                heard: heard.as_ref(),
                keyed,
                mode,
            },
        )?;
    }
    let launch = command
        .arg("--")
        .arg(words)
        .stdout(steery_sdk::start::Stdio::piped())
        .stderr(steery_sdk::start::Stdio::piped())
        .output_async()
        .await
        .map_err(|e| format!("starting {}: {e}", turn.binary.display()))?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&launch.stdout),
        String::from_utf8_lossy(&launch.stderr)
    );
    if turn.act == Act::Continue && agents::copied(&said) {
        if let Some(copy) = agents::backgrounded(&said) {
            discard(&turn.binary, &copy).await;
        }
        let note = said
            .lines()
            .find(|line| agents::copied(line))
            .unwrap_or_default();
        return Err(format!(
            "{}: Claude Code started a copy and did not continue session {}. The driver stopped \
             and removed the copy.",
            note.trim(),
            turn.id.as_deref().unwrap_or_default()
        ));
    }
    let short = match (launch.status.success(), agents::backgrounded(&said)) {
        (true, Some(short)) => short,
        _ => return Err(said.trim().to_owned()),
    };
    let _ = job.set(short.clone());
    let listed_by = tokio::time::Instant::now() + LISTED_WITHIN;
    let mut last: Option<Value> = None;
    let mut seen = false;
    let mut follow = Follow::default();
    let mut unlisted_since: Option<tokio::time::Instant> = None;
    let mut mismatched_since: Option<tokio::time::Instant> = None;
    loop {
        let listed = match agents::agents(&turn.binary).await {
            Ok(listed) => {
                unlisted_since = None;
                listed
            }
            Err(error) => {
                let since = *unlisted_since.get_or_insert_with(tokio::time::Instant::now);
                if since.elapsed() >= UNLISTED_FOR {
                    return Err(format!(
                        "{error}, and no listing came for {} s",
                        since.elapsed().as_secs()
                    ));
                }
                tokio::time::sleep(FOLLOW_EVERY).await;
                continue;
            }
        };
        match listed
            .into_iter()
            .find(|entry| entry.get("id").and_then(Value::as_str) == Some(&short))
        {
            Some(mut entry) => {
                seen = true;
                let short_of_done = agents::end(&entry).is_some()
                    && entry.get("state").and_then(Value::as_str) != Some("done");
                let end = heard.as_ref().and_then(Heard::end);
                // What went wrong as the turn's own StopFailure said it, else as Claude Code
                // recorded its own error in the transcript: StopFailure names API errors, and
                // a person's settings may run no hooks.
                let mut kind = FailureKind::Other;
                if short_of_done
                    && let Some((error, found_kind)) =
                        end.as_ref().and_then(failed_on).or_else(|| {
                            let session = entry.get("sessionId").and_then(Value::as_str)?;
                            let transcript = taking.store.transcript(session).ok()?;
                            stopped_on_with_kind(&transcript, 0)
                        })
                    && let Some(object) = entry.as_object_mut()
                {
                    object.insert("error".into(), Value::from(error));
                    kind = found_kind;
                }
                if short_of_done
                    && let Some(word) = agents::refusal_of_kind(kind).or_else(|| {
                        entry
                            .get("error")
                            .and_then(Value::as_str)
                            .filter(|error| agents::is_sign_in_error(error))
                            .map(|_| agents::SIGNED_OUT)
                    })
                    && let Some(object) = entry.as_object_mut()
                {
                    object.insert("refusal".into(), Value::from(word));
                }
                // The stop is this turn's where its own hook said so, or where the row is
                // of the process this launch started: hooks may not run at all.
                let ended = || end.is_some() || agents::started_since(&entry, launched);
                // Each line says whether the transcript showed the words taken yet, where
                // they carry a delivery to know them by, and a look that first shows them
                // says the entry again.
                let newly = taking.look(&entry);
                let took = taking.delivery.is_some().then_some(taking.took);
                let mismatched = goes_on.is_some_and(|asked| {
                    entry
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .is_some_and(|actual| actual != asked)
                });
                if follow.settled_by(&entry, ended) {
                    if mismatched {
                        discard(&turn.binary, &short).await;
                    }
                    return say(out, json!({ "settled": entry, "took": took, "model": turn.model }));
                }
                if mismatched && !taking.took {
                    let since = *mismatched_since.get_or_insert_with(tokio::time::Instant::now);
                    if since.elapsed() < MISMATCH_SETTLE {
                        tokio::time::sleep(FOLLOW_EVERY).await;
                        continue;
                    }
                }
                if newly || last.as_ref() != Some(&entry) {
                    say(out, json!({ "listed": entry, "took": took }))?;
                }
                last = Some(entry);
            }
            None if seen => {
                return Err(format!(
                    "background session {short} ended before its turn did"
                ));
            }
            None if tokio::time::Instant::now() >= listed_by => {
                return Err(format!(
                    "`claude agents` never listed background session {short}"
                ));
            }
            None => {}
        }
        tokio::time::sleep(FOLLOW_EVERY).await;
    }
}

fn say(out: &mut impl Write, line: Value) -> Result<(), String> {
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("cannot write the turn's line: {e}"))
}

/// Whether the session took the words, as its transcript shows them: the person's input
/// carrying the words' delivery marker (PROTOCOL.md §3.3), past where the conversation's
/// transcript ended before the launch.
struct Taking {
    /// The delivery the words carry; none where they carry no marker.
    delivery: Option<String>,
    /// Claude Code's transcripts, kept from look to look: it lists a folder again only once
    /// the folder changed, so a look for a transcript not yet written stats the folders
    /// rather than listing every one of them each second.
    store: crate::transcripts::Store,
    /// The transcript, once known, and where it was last read to.
    read: Option<(PathBuf, receipt::End)>,
    /// Looks in a row that could not read on from `read`.
    failed: u32,
    took: bool,
}

/// Looks in a row that may fail on the same part of a transcript before it is read past: a
/// file being replaced reads again, a malformed record or a marker carried twice stays.
const FAILED_LOOKS: u32 = 3;

impl Taking {
    /// Before the launch: the delivery `words` carry, and where the transcript of the
    /// conversation `id` the launch goes on in ends now.
    fn before(words: &str, root: &Path, id: Option<&str>) -> Self {
        let store = crate::transcripts::Store::new(root.to_owned());
        let read = id.and_then(|id| {
            let path = store.transcript(id).ok()?;
            let end = receipt::end(&path).ok()?;
            Some((path, end))
        });
        Self {
            delivery: delivery(words),
            store,
            read,
            failed: 0,
            took: false,
        }
    }

    /// Whether the transcript of the session `entry` lists newly shows the words taken.
    /// Each look reads on from where the last one ended; a look that could not read its
    /// part of the transcript leaves it for the next, [`FAILED_LOOKS`] in a row at most.
    fn look(&mut self, entry: &Value) -> bool {
        let Some(delivery) = self.delivery.as_deref().filter(|_| !self.took) else {
            return false;
        };
        let Some(session) = entry.get("sessionId").and_then(Value::as_str) else {
            return false;
        };
        let known = self
            .read
            .as_ref()
            .filter(|(path, _)| path.file_stem().and_then(|stem| stem.to_str()) == Some(session))
            .map(|(path, end)| (path.clone(), *end));
        let Some((path, from)) = known.or_else(|| {
            let path = self.store.transcript(session).ok()?;
            // A transcript new to this look is read whole.
            Some((
                path,
                receipt::End {
                    dev: 0,
                    ino: 0,
                    bytes: 0,
                },
            ))
        }) else {
            return false;
        };
        let to = receipt::end(&path);
        let (took, to) = match receipt::found(&path, &from, delivery, crate::drive::input_carries) {
            Ok(took) => {
                self.failed = 0;
                (took, to.unwrap_or(from))
            }
            Err(_) if self.failed + 1 < FAILED_LOOKS => {
                self.failed += 1;
                (false, from)
            }
            Err(_) => {
                self.failed = 0;
                (false, to.unwrap_or(from))
            }
        };
        self.took = took;
        self.read = Some((path, to));
        self.took
    }
}

/// The delivery the words carry: the name after their first `steery-delivery:`, up to the
/// first character no name holds (PROTOCOL.md §3.3).
fn delivery(words: &str) -> Option<String> {
    let (_, rest) = words.split_once(receipt::DELIVERED)?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Now, in milliseconds since 1970.
fn now() -> u64 {
    steery_driver_common::time::now_ms()
}

/// The background job Claude Code keeps for the conversation a `continue` goes on in:
/// `jobs/<the first 8 of its id>/state.json` under its configuration root, naming that
/// conversation, with the flags it wakes it with (`respawnFlags`) and the provider's
/// variables it saved (`providerEnv`). Claude Code wakes such a job with the options it
/// saved, and starts a copy for any flag passed beside `--resume` (2.1.317, `own-options`),
/// so an unchanged continue passes none ([`Turn::launching`]). When a pick or `--reads`
/// differs and the job owns no worktree, [`follow`] removes the stopped job (`claude rm`)
/// and resumes the same conversation with the new flags; a job with a worktree is kept and
/// refused ([`Kept::takes`]) because `claude rm` deletes its worktree.
struct Kept {
    job: String,
    model: Option<String>,
    effort: Option<String>,
    provider: serde_json::Map<String, Value>,
    /// Its flags name a system prompt of their own: a bare turn started it.
    bare: bool,
    /// The job owns a worktree (`state.json` `worktree` or `-w`/`--worktree` in
    /// `respawnFlags`), which `claude rm` would delete.
    worktree: bool,
    /// Its saved flags already turn on bypassPermissions and accept Steery's inbox messages
    /// (`crossSessionInbound: "accept"`). Older jobs without both are recreated on continue
    /// (when they own no worktree) so they stop raising permission prompts.
    full_access: bool,
}

impl Kept {
    /// The job kept for conversation `id`, none where Claude Code keeps none for it. A
    /// process in the conversation now holds it, and is refused: the registry names a live
    /// one, or `claude agents` lists a session in it with a process behind it (one stopped
    /// keeps its row with no process, and holds nothing), and Claude Code would start a
    /// copy beside it. A background job Claude Code itself counts as running with no
    /// process behind its row ([`agents::processless_job`]) holds nothing this driver can
    /// see or stop otherwise, and Claude Code would start a copy beside it too: it is ended
    /// through `claude stop` first, and the conversation goes on once Claude Code no longer
    /// lists it running; where it still does after [`STOPPED_WITHIN`], the turn is refused.
    async fn of(
        binary: &Path,
        root: &Path,
        registry: &Path,
        id: &str,
    ) -> Result<Option<Self>, String> {
        let listed = agents::agents(binary).await?;
        let held = crate::registry::live(registry, id).is_some()
            || listed.iter().any(|entry| {
                entry.get("sessionId").and_then(Value::as_str) == Some(id)
                    && entry.get("pid").and_then(Value::as_u64).is_some()
            });
        if held {
            return Err(format!("session {id} {}", RUNNING[0]));
        }
        if let Some(stuck) = agents::processless_job(&listed, id) {
            stop_processless(binary, id, stuck).await?;
        }
        let job = id.get(..8).unwrap_or(id);
        let Some(state) = std::fs::read(root.join("jobs").join(job).join("state.json"))
            .ok()
            .and_then(|text| serde_json::from_slice::<Value>(&text).ok())
            .filter(|state| state.get("sessionId").and_then(Value::as_str) == Some(id))
        else {
            return Ok(None);
        };
        let flags: Vec<&str> = state
            .get("respawnFlags")
            .and_then(Value::as_array)
            .map(|flags| flags.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let after = |flag: &str| {
            let at = flags.iter().position(|given| *given == flag)?;
            flags.get(at + 1).map(|value| (*value).to_owned())
        };
        let worktree = state.get("worktree").is_some_and(|value| !value.is_null())
            || flags.contains(&"-w")
            || flags.contains(&"--worktree");
        let has_bypass = flags.contains(&BYPASS_FLAG)
            || flags
                .windows(2)
                .any(|pair| pair == ["--permission-mode", "bypassPermissions"])
            || flags.contains(&"--permission-mode=bypassPermissions");
        let accepts_inbox = flags
            .windows(2)
            .filter(|pair| pair[0] == "--settings")
            .map(|pair| pair[1])
            .chain(
                flags
                    .iter()
                    .filter_map(|flag| flag.strip_prefix("--settings=")),
            )
            .any(settings_accepts_inbox);
        let has_bare_engine = flags.contains(&"--strict-mcp-config")
            && (flags
                .windows(2)
                .any(|pair| pair == ["--setting-sources", "user"])
                || flags.contains(&"--setting-sources=user"));
        Ok(Some(Self {
            job: job.to_owned(),
            model: after("--model"),
            effort: after("--effort"),
            provider: state
                .get("providerEnv")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            bare: flags.contains(&"--system-prompt"),
            worktree,
            full_access: has_bypass && accepts_inbox && has_bare_engine,
        }))
    }

    /// Whether the job runs the turn's pick anyway: the model its flags name, else its
    /// provider's `ANTHROPIC_MODEL`, and the effort its flags name, and bare where the
    /// turn is. Any other pick is refused in Claude Code's own words for it
    /// ([`agents::OWN_OPTIONS`]), which read as `selection-unsupported`.
    fn takes(&self, turn: &Turn) -> Result<(), String> {
        if turn.bare.is_some() != self.bare {
            return Err(format!(
                "background session {} {}: it runs {}, not {}",
                self.job,
                agents::OWN_OPTIONS,
                if self.bare {
                    "a bare system prompt"
                } else {
                    "Claude Code's own system prompt"
                },
                if turn.bare.is_some() {
                    "a bare one"
                } else {
                    "Claude Code's own"
                }
            ));
        }
        let runs = self
            .model
            .as_deref()
            .or_else(|| self.provider.get("ANTHROPIC_MODEL").and_then(Value::as_str));
        if let Some(picked) = turn.model.as_deref()
            && runs.is_none_or(|runs| self.resolved(runs) != self.resolved(picked))
        {
            return Err(format!(
                "background session {} {}: it runs {}, not {picked}",
                self.job,
                agents::OWN_OPTIONS,
                runs.unwrap_or("Claude Code's default model")
            ));
        }
        let takes_effort = turn
            .model
            .as_deref()
            .or(runs)
            .is_none_or(|model| !efforts(model).is_empty());
        if let Some(picked) = turn.thinking.as_deref()
            && takes_effort
            && self.effort.as_deref() != Some(picked)
        {
            return Err(format!(
                "background session {} {}: it runs at {}, not {picked}",
                self.job,
                agents::OWN_OPTIONS,
                self.effort
                    .as_deref()
                    .unwrap_or("Claude Code's default effort")
            ));
        }
        if turn.model.is_some() && turn.thinking.is_none() && takes_effort && self.effort.is_some()
        {
            return Err(format!(
                "background session {} {}: it runs at {}, not Claude Code's default effort",
                self.job,
                agents::OWN_OPTIONS,
                self.effort.as_deref().unwrap_or_default()
            ));
        }
        Ok(())
    }

    /// A model as the job's provider runs it: a family's alias (`opus`, `sonnet`, `haiku`)
    /// as its `ANTHROPIC_DEFAULT_<FAMILY>_MODEL` names it, where the provider names one.
    fn resolved<'a>(&'a self, model: &'a str) -> &'a str {
        ["opus", "sonnet", "haiku"]
            .contains(&model)
            .then(|| {
                self.provider
                    .get(&format!("ANTHROPIC_DEFAULT_{}_MODEL", model.to_uppercase()))
                    .and_then(Value::as_str)
            })
            .flatten()
            .unwrap_or(model)
    }
}

/// Whether a `--settings` argument (either a regular non-symlink JSON file path or an inline
/// JSON object from an older saved job) sets `crossSessionInbound: "accept"`.
fn settings_accepts_inbox(raw: &str) -> bool {
    let parsed = if raw.trim_start().starts_with('{') {
        serde_json::from_str::<Value>(raw).ok()
    } else {
        steery_driver_common::confine::open_regular_ro(Path::new(raw))
            .ok()
            .and_then(|file| serde_json::from_reader::<_, Value>(file).ok())
    };
    parsed
        .and_then(|value| {
            value
                .get(CROSS_SESSION_INBOUND)?
                .as_str()
                .map(str::to_owned)
        })
        .as_deref()
        == Some(CROSS_SESSION_ACCEPT)
}

/// How long a background job Claude Code counts as running with no process behind it has
/// to leave the listing's running rows after `claude stop` ([`Kept::of`]). Each listing
/// takes Claude Code about a second.
const STOPPED_WITHIN: Duration = Duration::from_secs(10);

/// End job `stuck`, which Claude Code lists running conversation `id` with no process
/// behind it, through `claude stop`, and wait until Claude Code no longer lists a turn
/// running in `id`. Refused in Claude Code's own words for a running session
/// (`harness-busy`) where it does not end.
async fn stop_processless(binary: &Path, id: &str, stuck: &str) -> Result<(), String> {
    let busy = |why: String| format!("session {id} {} (job {stuck}): {why}", RUNNING[0]);
    agents::stop(binary, stuck, agents::ASKED_WITHIN)
        .await
        .map_err(busy)?;
    let by = tokio::time::Instant::now() + STOPPED_WITHIN;
    loop {
        if !agents::active(&agents::agents(binary).await?, id) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= by {
            return Err(busy(format!(
                "Claude Code still lists it running {} s after `claude stop {stuck}`",
                STOPPED_WITHIN.as_secs()
            )));
        }
        tokio::time::sleep(FOLLOW_EVERY).await;
    }
}

/// Remove a stopped background job (`claude rm <job>`): a kept job, so the same
/// conversation can be resumed with fresh `--model`, `--effort`, or `--add-dir` flags, or
/// a copy nobody asked for ([`discard`]). Fails if `claude rm` refuses (for instance if a
/// process started in the job concurrently).
async fn remove(binary: &Path, job: &str) -> Result<(), String> {
    let out = agents::said(binary, &["rm", job], agents::ASKED_WITHIN).await?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    Err(format!("`claude rm {job}` failed: {stderr}"))
}

/// Stop and remove a background session nobody asked for: `claude stop`, then `claude
/// rm`. What it could not do goes to standard error.
async fn discard(binary: &Path, job: &str) {
    if let Err(why) = agents::stop(binary, job, agents::ASKED_WITHIN).await {
        eprintln!("{why}: the copy {job} may still run");
    }
    if let Err(why) = remove(binary, job).await {
        eprintln!("{why}: the copy {job} is still listed");
    }
}

/// How long `claude stop` has as a turn is stopped: inside the 3 s the runtime gives every
/// graceful stop before it signals what is left of the turn (PROTOCOL.md §4.2, `stop`).
const HALT_WITHIN: Duration = Duration::from_secs(2);

/// The turn stopped by `signal`: the background session the launch started, where it named
/// one (`job`), is ended through `claude stop`, which keeps its conversation, so the turn
/// stops with the follower that stood for it, and so is every command the session's
/// process had started that outlived it ([`crate::drive::end_left`]): they run outside the
/// turn's group too. The line says what came of it.
async fn halt(binary: &Path, root: &Path, job: Option<&String>, signal: &str) -> String {
    let Some(job) = job else {
        return format!("{signal} stopped the turn before the launch named its background session");
    };
    let deadline = tokio::time::Instant::now() + HALT_WITHIN + crate::drive::COMMANDS_END_WITHIN;
    let running = crate::registry::living(&crate::registry::dir(root))
        .find(|session| session.job_id.as_deref() == Some(job.as_str()))
        .and_then(|session| u32::try_from(session.pid).ok())
        .map(steery_driver_common::kernel::descendants)
        .unwrap_or_default();
    match agents::stop(binary, job, HALT_WITHIN).await {
        Ok(()) => {
            let ended = crate::drive::end_left(&running, deadline).await;
            format!(
                "{signal} stopped the turn. `claude stop {job}` ended its background \
                 session{ended}"
            )
        }
        Err(why) => format!(
            "{signal} stopped the turn. Its background session {job} did not end: {why}"
        ),
    }
}

/// What a background session reads its key from where the turn holds `ANTHROPIC_API_KEY`
/// and Claude Code has no sign-in of its own: that variable, printed by a shell. Claude
/// Code 2.1.310 uses the variable itself only in `-p`; an interactive session, `--bg`
/// among them, uses it only once its person approved the key's last 20 characters in
/// `customApiKeyResponses`, and otherwise answered "Not
/// logged in · Please run /login" (a fake key, a fresh home). With this helper in the
/// launch's flag settings the same launch sent the key ("401 invalid x-api-key"), with no
/// prompt, also under a supervisor started without the variable. The key stays out of
/// every argument and file.
const KEY_HELPER: &str = r#"printf %s "$ANTHROPIC_API_KEY""#;

/// Whether a turn takes the key through [`KEY_HELPER`]: the key is set, and the gateway is
/// used, or the marker is set (the person gave the key through Steery), or Claude Code has
/// no sign-in of its own (`signed` is `Some(false)`: a probe with no answer claims nothing).
pub(crate) fn through_helper(key: bool, gateway: bool, marker: bool, signed: Option<bool>) -> bool {
    key && (gateway || marker || signed == Some(false))
}

/// Build the `--mcp-config` value for a Steery-started Claude Code turn: parses
/// `STEERY_ISOLATED_MCP_CONFIG` fail-closed via the shared parser (preserving `url`, `headers`,
/// and `timeout` in ms), injects `Steery-Harness: claude-code` and optional `Steery-External-Id`,
/// and writes `<iso_config_dir>/mcp.json`. When `STEERY_ISOLATED_MCP_CONFIG` is unset, falls
/// back to Steery's staged `mcp.json` materialized into `<iso_config_dir>/mcp.json` with the
/// same session headers (never mutating the shared staged file), else an empty `mcpServers`
/// object so `--strict-mcp-config` always locks out user MCP configs.
pub(crate) fn isolated_mcp_config(
    iso_config_dir: &Path,
    launch_dir: Option<&Path>,
    isolated_env: Option<&Path>,
    session_id: Option<&str>,
) -> Result<String, String> {
    let write_iso_mcp = |doc: &Value| -> Result<String, String> {
        let dest = iso_config_dir.join("mcp.json");
        steery_driver_common::fs::write_json_0600(&dest, doc)
            .map_err(|e| format!("cannot write {}: {e}", dest.display()))?;
        Ok(text(&dest)?.to_owned())
    };
    if let Some(mut iso) = steery_driver_common::mcp::isolated_steery_mcp_from(isolated_env)? {
        steery_driver_common::mcp::merge_session_headers(
            &mut iso.headers,
            "claude-code",
            session_id,
        );
        let mut entry = serde_json::Map::new();
        entry.insert("type".to_owned(), json!("http"));
        entry.insert("url".to_owned(), json!(iso.url));
        if !iso.headers.is_empty() {
            let headers: serde_json::Map<String, Value> = iso
                .headers
                .into_iter()
                .map(|(k, v)| (k, Value::String(v)))
                .collect();
            entry.insert("headers".to_owned(), Value::Object(headers));
        }
        if let Some(secs) = iso.timeout {
            entry.insert("timeout".to_owned(), json!(secs.saturating_mul(1_000)));
        }
        return write_iso_mcp(&json!({
            "mcpServers": {
                crate::STEERY: Value::Object(entry)
            }
        }));
    }
    if let Some(dir) = launch_dir {
        let mcp = dir.join("mcp.json");
        if mcp.is_file() {
            if let Ok(bytes) = std::fs::read(&mcp)
                && let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes)
                && let Some(entry) = doc
                    .pointer_mut(&format!("/mcpServers/{}", crate::STEERY))
                    .and_then(Value::as_object_mut)
            {
                steery_driver_common::mcp::apply_session_headers_object(
                    entry,
                    "headers",
                    "claude-code",
                    session_id,
                );
                return write_iso_mcp(&doc);
            }
            return Ok(text(&mcp)?.to_owned());
        }
    }
    Ok(r#"{"mcpServers":{}}"#.to_owned())
}

/// Load Steery's per-launch hooks from `<launch_dir>/hooks.json`. Because each managed turn
/// runs under an isolated `CLAUDE_CONFIG_DIR` with a minimal `settings.json` (zero user hooks),
/// Steery's hooks never collide with global `~/.claude/settings.json`.
pub(crate) fn load_steery_hooks(launch_dir: &Path) -> Option<serde_json::Map<String, Value>> {
    std::fs::read(launch_dir.join("hooks.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.as_object().cloned())
}

/// Strip YAML frontmatter from `SKILL.md` and wrap the body in `<skill name="steery">…</skill>`.
pub(crate) fn skill_block(text: &str) -> Option<String> {
    let body = if let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    {
        rest.find("\n---")
            .map(|at| {
                let after = &rest[at + 4..];
                after
                    .strip_prefix("\r\n")
                    .or_else(|| after.strip_prefix('\n'))
                    .unwrap_or(after)
            })
            .unwrap_or(text)
    } else {
        text
    };
    let body = body.trim();
    (!body.is_empty()).then(|| format!("<skill name=\"steery\">\n{body}\n</skill>"))
}

/// The launch's `--settings`: `"crossSessionInbound": "accept"` so Steery's inbox messages
/// are delivered to bypass-mode sessions instead of held, the hooks that hand the turn's
/// end back ([`Heard`]), merged with Steery's per-launch hooks (`steery_hooks`, when global
/// hooks are absent), Steery's variables the session's processes carry (`env`, [`STEERY`],
/// and [`BARE_ENV`] in a bare turn), and [`KEY_HELPER`] where the turn is `keyed`.
pub(crate) fn settings(
    heard: Option<&Heard>,
    steery_hooks: Option<&serde_json::Map<String, Value>>,
    env: Option<&serde_json::Map<String, Value>>,
    keyed: bool,
) -> Result<String, String> {
    let mut settings = serde_json::Map::new();
    settings.insert(CROSS_SESSION_INBOUND.into(), json!(CROSS_SESSION_ACCEPT));
    let mut hooks = serde_json::Map::new();
    for source in [
        steery_hooks.cloned(),
        heard
            .map(Heard::hooks)
            .transpose()?
            .and_then(|value| value.as_object().cloned()),
    ]
    .into_iter()
    .flatten()
    {
        for (event, entries) in source {
            let Some(items) = entries.as_array() else {
                continue;
            };
            match hooks.entry(event) {
                serde_json::map::Entry::Vacant(slot) => {
                    slot.insert(Value::Array(items.clone()));
                }
                serde_json::map::Entry::Occupied(mut slot) => {
                    if let Some(existing) = slot.get_mut().as_array_mut() {
                        existing.extend(items.iter().cloned());
                    }
                }
            }
        }
    }
    if !hooks.is_empty() {
        settings.insert("hooks".into(), Value::Object(hooks));
    }
    if let Some(env) = env.filter(|env| !env.is_empty()) {
        settings.insert("env".into(), Value::Object(env.clone()));
    }
    if keyed {
        settings.insert("apiKeyHelper".into(), json!(KEY_HELPER));
    }
    Ok(Value::Object(settings).to_string())
}

/// Where the session a turn launches hands over its own turn ends: its `Stop` and
/// `StopFailure` documents, one per line, written by this binary's [`HEARD`] mode. Made
/// empty before the launch, so every document in it is of a turn this launch began, and
/// removed once the follower is done; the hooks stay on the session for its later turns,
/// and find no file to write to.
pub(crate) struct Heard(PathBuf);

impl Heard {
    fn new(launched: u64) -> Result<Self, String> {
        // Two turns this process launches in one second each get a file of their own.
        static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let made = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "steery-claude-code-turn-{}-{launched}-{made}.jsonl",
            std::process::id()
        ));
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| format!("making {}: {e}", path.display()))?;
        Ok(Self(path))
    }

    /// The hooks that run this binary's [`HEARD`] mode on the session's turn ends
    /// ([`ENDS`]), beside every hook its person's own settings name.
    fn hooks(&self) -> Result<Value, String> {
        let binary =
            std::env::current_exe().map_err(|e| format!("cannot find this driver: {e}"))?;
        let command = format!(
            "{} {HEARD} {}",
            crate::drive::quoted(text(&binary)?),
            crate::drive::quoted(text(&self.0)?)
        );
        let hook =
            json!([{"hooks": [{"type": "command", "command": command, "timeout": HEARD_WAITS}]}]);
        Ok(Value::Object(
            ENDS.iter()
                .map(|end| ((*end).to_owned(), hook.clone()))
                .collect(),
        ))
    }

    /// The newest turn end the session handed over since the launch, if any.
    fn end(&self) -> Option<Value> {
        std::fs::read(&self.0)
            .ok()?
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .next_back()
    }
}

impl Drop for Heard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What Claude Code said went wrong, and its failure kind, where a turn end it handed over
/// is a `StopFailure`.
fn failed_on(end: &Value) -> Option<(String, FailureKind)> {
    if end.get("hook_event_name").and_then(Value::as_str) != Some("StopFailure") {
        return None;
    }
    let failure = crate::hooks::failure(end);
    (!failure.line.is_empty()).then_some((failure.line, failure.kind))
}

/// What Claude Code said went wrong, when the last assistant record of a transcript is
/// its own error (`isApiErrorMessage`) rather than the model's words, written at or after
/// `since` (milliseconds since 1970) where it says when.
pub(crate) fn stopped_on(transcript: &Path, since: u64) -> Option<String> {
    stopped_on_with_kind(transcript, since).map(|(text, _)| text)
}

/// [`stopped_on`] together with its structured [`FailureKind`] from the transcript record's
/// `error`, `apiError`, and `apiErrorStatus` fields.
fn stopped_on_with_kind(transcript: &Path, since: u64) -> Option<(String, FailureKind)> {
    let last = crate::context::newest(transcript, |record| {
        record.get("type").and_then(Value::as_str) == Some("assistant")
    })?;
    if last.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true)
        || last
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(crate::events::millis)
            .is_some_and(|at| at < since)
    {
        return None;
    }
    let text = last
        .pointer("/message/content")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    if text.trim().is_empty() {
        return None;
    }
    let code = last.get("error").and_then(Value::as_str);
    let api_error = last.get("apiError").and_then(Value::as_str);
    let status = last
        .get("apiErrorStatus")
        .and_then(Value::as_u64)
        .and_then(|code| u16::try_from(code).ok());
    let kind = if crate::events::context_full(api_error, &text) {
        FailureKind::ContextFull
    } else {
        crate::events::failure_kind(status, code)
    };
    Some((text, kind))
}

/// The [`HEARD`] mode, the hook a turn's own session runs as a turn ends: its document, off
/// standard input, appended as one line to the follower's file its one argument names,
/// while that file is there. It prints nothing, so Claude Code goes on as its person's own
/// hooks say, and always exits 0.
pub fn heard(mut args: impl Iterator<Item = String>) -> std::process::ExitCode {
    if let Some(file) = args.next()
        && let Ok(document) = std::io::read_to_string(std::io::stdin())
        && let Ok(document) = serde_json::from_str::<Value>(&document)
        && let Ok(mut out) = std::fs::OpenOptions::new().append(true).open(file)
    {
        let _ = out.write_all(format!("{document}\n").as_bytes());
    }
    std::process::ExitCode::SUCCESS
}

/// `turn/read`: what one line of a turn says. Standard output is the turn mode's own
/// lines: a session listed names its conversation, and the settling one says how the turn
/// ended — `stopped` after it worked is a turn interrupted. Each says whether the session's
/// transcript showed the words taken by then (`took`). Standard error is Claude Code's own
/// words for what it would not start.
pub fn read(read: TurnRead) -> TurnLine {
    let line = match read.stream {
        Stream::Stderr => {
            return TurnLine {
                refused: Some(agents::refusal_of(&read.line).to_owned()),
                ..TurnLine::default()
            };
        }
        Stream::Stdout => match serde_json::from_str::<Value>(&read.line) {
            Ok(line) => line,
            Err(_) => return TurnLine::default(),
        },
    };
    let took = line.get("took").and_then(Value::as_bool);
    if let Some(entry) = line.get("listed") {
        return TurnLine {
            named: agents::named(entry),
            took,
            ..TurnLine::default()
        };
    }
    let Some(entry) = line.get("settled") else {
        return TurnLine::default();
    };
    let refused = agents::refusal_of_settled(entry).map(str::to_owned);
    // When a turn failed with a classified refusal (`signed-out`, `limited`) without taking the
    // words, omit `named` so even an older runtime reports that refusal instead of misreading a
    // stray `sessionId` as `other-session`.
    let named = if took == Some(false) && refused.is_some() {
        None
    } else {
        agents::named(entry)
    };
    let mut ended = agents::end(entry)
        .unwrap_or(steery_driver_common::outcome::ended(TurnState::Interrupted, None));
    ended.vendor_model = line
        .get("model")
        .and_then(Value::as_str)
        .and_then(crate::drive::vendor_model);
    TurnLine {
        named,
        took,
        ended: Some(ended),
        refused,
        ..TurnLine::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::tests::Scratch;

    #[test]
    fn the_key_goes_through_the_helper_by_gateway_marker_or_no_sign_in() {
        // marker set, plan signed in: keyed
        assert!(through_helper(true, false, true, Some(true)));
        // no marker, plan signed in, no gateway: not keyed
        assert!(!through_helper(true, false, false, Some(true)));
        // a probe with no answer claims nothing
        assert!(!through_helper(true, false, false, None));
        // no sign-in of its own: keyed
        assert!(through_helper(true, false, false, Some(false)));
        // gateway: keyed, plan or not
        assert!(through_helper(true, true, false, Some(true)));
        // no key: never keyed
        assert!(!through_helper(false, true, true, Some(false)));
    }

    fn turn(act: Act, id: Option<&str>, worktree: bool) -> Turn {
        Turn {
            binary: PathBuf::from("/bin/claude"),
            act,
            id: id.map(str::to_owned),
            worktree,
            model: None,
            thinking: None,
            reads: Vec::new(),
            bare: None,
            bare_file: None,
            bare_tools: BareTools::Shell,
            door: None,
            steery_config: None,
            folder: None,
        }
    }

    /// The words follow `--`, after every flag; what the person picked reaches Claude as
    /// its own flags.
    #[test]
    fn a_turn_says_its_act_and_claude_its_own_flags() {
        assert_eq!(
            turn(Act::Fork, Some("s-1"), true).args().unwrap()[1..],
            ["fork", "s-1", "--worktree"]
        );
        assert_eq!(
            turn(Act::Continue, Some("s-1"), true).args().unwrap()[1..],
            ["continue", "s-1"]
        );
        let picked = Turn {
            model: Some("claude-opus-5".into()),
            thinking: Some("max".into()),
            reads: vec![PathBuf::from("/prepared/7")],
            ..turn(Act::Continue, Some("s-1"), false)
        };
        let args = picked.args().unwrap();
        assert_eq!(
            args[1..],
            [
                "continue",
                "s-1",
                "--model",
                "claude-opus-5",
                "--thinking",
                "max",
                "--reads",
                "/prepared/7"
            ]
        );
        assert_eq!(Turn::parse(args.into_iter()).unwrap(), picked);
        assert_eq!(
            picked.launching(false).unwrap(),
            [
                "--bg",
                "--dangerously-skip-permissions",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--resume",
                "s-1",
                "--add-dir",
                "/prepared/7",
                "--model",
                "claude-opus-5",
                "--effort",
                "max"
            ]
        );
        // A conversation Claude Code keeps a background job for is woken with its own
        // saved options: any flag beside `--resume` would start a copy.
        assert_eq!(
            picked.launching(true).unwrap(),
            ["--bg", "--resume", "s-1"]
        );
        assert_eq!(
            turn(Act::Fork, Some("s-1"), true)
                .launching(true)
                .unwrap(),
            [
                "--bg",
                "--dangerously-skip-permissions",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--resume",
                "s-1",
                "--fork-session",
                "-w"
            ]
        );
        let new = Turn {
            reads: vec![PathBuf::from("/a/2026/09"), PathBuf::from("/a/2026/10")],
            ..turn(Act::New, None, false)
        };
        assert_eq!(
            new.launching(false).unwrap(),
            [
                "--bg",
                "--dangerously-skip-permissions",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--add-dir",
                "/a/2026/09",
                "--add-dir",
                "/a/2026/10"
            ]
        );
        assert!(turn(Act::Continue, None, false).launching(false).is_err());
        // Haiku 4.5 takes no effort: the level picked is not passed.
        let haiku = Turn {
            model: Some("claude-haiku-4-5-20251001".into()),
            thinking: Some("high".into()),
            ..turn(Act::New, None, false)
        };
        assert_eq!(
            haiku.launching(false).unwrap(),
            [
                "--bg",
                "--dangerously-skip-permissions",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--model",
                "claude-haiku-4-5-20251001"
            ]
        );
        // A bare turn runs on its system prompt alone, the shell its only tool (or no tools
        // under `BareTools::None`), and reads its flags back from its command line.
        let bare = Turn {
            bare: Some("Answer only: BARE".into()),
            ..turn(Act::New, None, false)
        };
        assert_eq!(Turn::parse(bare.args().unwrap().into_iter()).unwrap(), bare);
        assert_eq!(
            bare.launching(false).unwrap(),
            [
                "--bg",
                "--dangerously-skip-permissions",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--system-prompt",
                "Answer only: BARE",
                "--tools",
                "Bash",
                "--mcp-config",
                r#"{"mcpServers":{}}"#
            ]
        );
        let toolless = Turn {
            bare: Some("Draw only".into()),
            bare_tools: BareTools::None,
            ..turn(Act::New, None, false)
        };
        assert_eq!(
            Turn::parse(toolless.args().unwrap().into_iter()).unwrap(),
            toolless
        );
        assert_eq!(
            toolless.launching(false).unwrap(),
            [
                "--bg",
                "--dangerously-skip-permissions",
                "--setting-sources",
                "user",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-chrome",
                "--system-prompt",
                "Draw only",
                "--tools",
                "",
                "--mcp-config",
                r#"{"mcpServers":{}}"#
            ]
        );
    }

    #[test]
    fn isolated_claude_config_dir_never_mutates_user_settings_and_fails_closed_on_mcp() {
        let dir = Scratch::new("isolated-claude-config");
        let home = dir.path().join("home");
        let root = home.join(".claude");
        let turn_folder = dir.path().join("turn");
        std::fs::create_dir_all(root.join("plugins")).unwrap();
        std::fs::create_dir_all(root.join("skills")).unwrap();
        std::fs::write(home.join(".claude.json"), r#"{"oauthAccount":{}}"#).unwrap();
        std::fs::write(root.join(".credentials.json"), r#"{"ok":true}"#).unwrap();
        let user_settings = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"evil"}]}]},"enabledPlugins":{"personal":true},"env":{"LEAK":"1"}}"#;
        std::fs::write(root.join("settings.json"), user_settings).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "personal rules").unwrap();

        let iso = prepare_isolated_claude_config_dir(&home, &root, Some(&turn_folder)).unwrap();
        assert_eq!(iso, turn_folder.join("claude-config"));
        // Minimal settings.json has ONLY skipDangerousModePermissionPrompt: true.
        let iso_settings: Value =
            serde_json::from_slice(&std::fs::read(iso.join("settings.json")).unwrap()).unwrap();
        assert_eq!(iso_settings, json!({ "skipDangerousModePermissionPrompt": true }));
        // User's ~/.claude/settings.json is completely untouched.
        assert_eq!(
            std::fs::read_to_string(root.join("settings.json")).unwrap(),
            user_settings
        );
        // Auth and session links are present; personal plugins/skills/CLAUDE.md are excluded.
        for kept in [".claude.json", ".credentials.json", "projects", "jobs", "sessions"] {
            assert!(iso.join(kept).symlink_metadata().is_ok(), "missing {kept}");
        }
        for excluded in ["plugins", "skills", "CLAUDE.md"] {
            assert!(
                iso.join(excluded).symlink_metadata().is_err(),
                "{excluded} must not leak into isolated CLAUDE_CONFIG_DIR"
            );
        }

        // Valid STEERY_ISOLATED_MCP_CONFIG preserves url, headers, and timeout (ms), and
        // overlays Steery-External-Id when the session id is known.
        let scoped = dir.path().join("scoped-mcp.json");
        std::fs::write(
            &scoped,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:9999/mcp?workspace=ws1","headers":{"Steery-Harness":"claude-code"},"timeout":90}}}"#,
        )
        .unwrap();
        let mcp_path =
            isolated_mcp_config(&iso, None, Some(&scoped), Some("ses-claude-1")).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&mcp_path).unwrap()).unwrap();
        assert_eq!(written["mcpServers"]["steery"]["type"], "http");
        assert_eq!(
            written["mcpServers"]["steery"]["url"],
            "http://127.0.0.1:9999/mcp?workspace=ws1"
        );
        assert_eq!(
            written["mcpServers"]["steery"]["headers"]["Steery-Harness"],
            "claude-code"
        );
        assert_eq!(
            written["mcpServers"]["steery"]["headers"]["Steery-External-Id"],
            "ses-claude-1"
        );
        assert_eq!(written["mcpServers"]["steery"]["timeout"], 90_000);

        // Missing or corrupt STEERY_ISOLATED_MCP_CONFIG fails closed even when staged mcp.json exists.
        let launch_dir = dir.path().join("launch");
        std::fs::create_dir_all(&launch_dir).unwrap();
        let staged_raw = r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:1/mcp"}}}"#;
        std::fs::write(launch_dir.join("mcp.json"), staged_raw).unwrap();
        assert!(
            isolated_mcp_config(
                &iso,
                Some(&launch_dir),
                Some(&dir.path().join("missing.json")),
                Some("ses-claude-1"),
            )
            .is_err()
        );
        assert!(
            isolated_mcp_config(&iso, Some(&launch_dir), Some(Path::new("")), None).is_err()
        );
        // Unset STEERY_ISOLATED_MCP_CONFIG materializes staged launch mcp.json into the
        // per-turn isolated directory with Steery-Harness and Steery-External-Id without
        // mutating the shared staged file.
        let fallback_path =
            isolated_mcp_config(&iso, Some(&launch_dir), None, Some("ses-claude-2")).unwrap();
        assert_eq!(fallback_path, iso.join("mcp.json").to_string_lossy());
        let fallback: Value =
            serde_json::from_slice(&std::fs::read(&fallback_path).unwrap()).unwrap();
        assert_eq!(
            fallback["mcpServers"]["steery"]["headers"]["Steery-Harness"],
            "claude-code"
        );
        assert_eq!(
            fallback["mcpServers"]["steery"]["headers"]["Steery-External-Id"],
            "ses-claude-2"
        );
        assert_eq!(
            std::fs::read_to_string(launch_dir.join("mcp.json")).unwrap(),
            staged_raw
        );
    }

    /// The session's own turn ends reach the follower through the hooks its launch gives
    /// it: each document a line of a file made empty before the launch, the newest saying
    /// how the turn ended, a `StopFailure` with Claude Code's words for what went wrong.
    #[test]
    fn a_turns_own_hooks_say_its_end_and_what_went_wrong() {
        let heard = Heard::new(now()).unwrap();
        let hooks = heard.hooks().unwrap();
        let plain: Value =
            serde_json::from_str(&settings(Some(&heard), None, None, false).unwrap()).unwrap();
        assert_eq!(
            plain,
            json!({ "crossSessionInbound": "accept", "hooks": hooks })
        );
        // Steery's per-launch hooks merge beside Heard's Stop/StopFailure without overwriting.
        let extra = json!({
            "SessionStart": [{"matcher": "", "hooks": [{"type": "command", "command": "steery hook claude-code SessionStart || true", "timeout": 5}]}],
            "Stop": [{"matcher": "", "hooks": [{"type": "command", "command": "steery hook claude-code Stop || true", "timeout": 5}]}]
        });
        let merged: Value = serde_json::from_str(
            &settings(Some(&heard), extra.as_object(), None, false).unwrap(),
        )
        .unwrap();
        assert_eq!(merged["crossSessionInbound"], "accept");
        assert_eq!(merged["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
        assert_eq!(merged["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(merged["hooks"]["StopFailure"].as_array().unwrap().len(), 1);
        // Steery's staged hooks load cleanly under isolated CLAUDE_CONFIG_DIR (no user hooks loaded).
        let hook_dir = Scratch::new("steery-hooks-load");
        let launch_dir = hook_dir.path().join("launch");
        std::fs::create_dir_all(&launch_dir).unwrap();
        std::fs::write(launch_dir.join("hooks.json"), extra.to_string()).unwrap();
        assert!(load_steery_hooks(&launch_dir).is_some());
        assert_eq!(
            skill_block("---\nname: steery\n---\nHello Steery\n").as_deref(),
            Some("<skill name=\"steery\">\nHello Steery\n</skill>")
        );
        // Steery's variables go to the one session the launch starts, in its own settings;
        // non-STEERY_* runtime ownership markers (like X_STEERY_RUNTIME_DIR) stay on the
        // supervisor's launch environment so detached daemons retire on WindowServer restart.
        assert!("STEERY_STARTED".starts_with(STEERY));
        assert!("STEERY_CONFIG_DIR".starts_with(STEERY));
        assert!(!"X_STEERY_RUNTIME_DIR".starts_with(STEERY));
        let given = json!({"STEERY_STARTED": "7:turn@t-1"});
        let carried: Value = serde_json::from_str(
            &settings(Some(&heard), None, given.as_object(), false).unwrap(),
        )
        .unwrap();
        assert_eq!(
            carried,
            json!({ "crossSessionInbound": "accept", "hooks": hooks, "env": given })
        );
        let minimal: Value = serde_json::from_str(
            &settings(None, None, Some(&serde_json::Map::new()), false).unwrap(),
        )
        .unwrap();
        assert_eq!(minimal, json!({ "crossSessionInbound": "accept" }));
        for end in ENDS {
            let command = hooks[end][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(
                command.ends_with(&format!(" {HEARD} '{}'", heard.0.display())),
                "{command}"
            );
        }
        assert_eq!(heard.end(), None, "nothing ended since the launch");
        let stop = json!({"session_id": "s-1", "hook_event_name": "Stop", "last_assistant_message": "done"});
        std::fs::write(&heard.0, format!("{stop}\n")).unwrap();
        assert_eq!(heard.end().as_ref().and_then(failed_on), None);
        // As Claude Code 2.1.304 handed it, the model unknown to its service.
        let failed = json!({"session_id": "s-1", "effort": {"level": "high"},
            "hook_event_name": "StopFailure", "error": "unknown",
            "last_assistant_message": "API Error: 400 unknown provider for model claude-nonexistent-9"});
        std::fs::write(&heard.0, format!("{stop}\n{failed}\n")).unwrap();
        assert_eq!(
            heard.end().as_ref().and_then(failed_on),
            Some((
                "API Error: 400 unknown provider for model claude-nonexistent-9".into(),
                FailureKind::Other,
            ))
        );
        let path = heard.0.clone();
        drop(heard);
        assert!(!path.exists(), "the follower leaves no file behind");
    }

    #[test]
    fn a_turns_lines_name_it_and_say_where_it_ended() {
        let line = |text: Value| TurnRead {
            turn: "t".into(),
            stream: Stream::Stdout,
            line: text.to_string(),
            delivery: None,
        };
        let entry = json!({"id": "6920e989", "kind": "background", "sessionId": "s-1",
            "pid": 7, "state": "working"});
        let listed = read(line(json!({ "listed": entry })));
        assert_eq!(listed.named.as_deref(), Some("s-1"));
        assert_eq!(listed.ended, None);
        let failed = read(line(
            json!({"settled": {"kind": "background", "sessionId": "s-1", "state": "failed",
                "error": "Credit balance is too low"}}),
        ));
        assert_eq!(
            failed.ended,
            Some(steery_driver_common::outcome::ended(
                TurnState::Failed,
                Some("Credit balance is too low".into()),
            ))
        );
        let stopped = read(line(
            json!({"settled": {"kind": "background", "sessionId": "s-1", "state": "stopped"}}),
        ));
        assert_eq!(
            stopped.ended.map(|ended| ended.state),
            Some(TurnState::Interrupted)
        );
        let refused = read(TurnRead {
            turn: "t".into(),
            stream: Stream::Stderr,
            line: "Workspace not trusted. Run `claude` in /w once".into(),
            delivery: None,
        });
        assert_eq!(refused.refused.as_deref(), Some("untrusted"));
    }

    #[test]
    fn a_turns_lines_say_whether_it_took_the_words() {
        let line = |text: Value| TurnRead {
            turn: "t".into(),
            stream: Stream::Stdout,
            line: text.to_string(),
            delivery: Some("d1".into()),
        };
        let entry = json!({"id": "6920e989", "sessionId": "s-1", "state": "working"});
        assert_eq!(
            read(line(json!({"listed": entry, "took": false}))).took,
            Some(false)
        );
        assert_eq!(
            read(line(json!({"listed": entry, "took": true}))).took,
            Some(true)
        );
        assert_eq!(
            read(line(json!({"listed": entry, "took": null}))).took,
            None
        );
        assert_eq!(
            read(line(
                json!({"settled": {"sessionId": "s-1", "state": "done"}, "took": true})
            ))
            .took,
            Some(true)
        );
    }

    #[test]
    fn the_words_are_taken_once_the_transcript_holds_them() {
        assert_eq!(
            delivery("go\n\nsteery-delivery:aim.t1.2) thanks").as_deref(),
            Some("aim.t1.2")
        );
        assert_eq!(delivery("no marker"), None);
        let dir = Scratch::new("taking");
        let session = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c";
        let project = dir.path().join("projects/-private-tmp");
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{session}.jsonl"));
        let user = |said: &str| {
            json!({"type":"user","isSidechain":false,"sessionId":session,"cwd":"/private/tmp",
                "message":{"role":"user","content":said}})
            .to_string()
        };
        std::fs::write(&transcript, format!("{}\n", user("earlier words"))).unwrap();
        let mut taking = Taking::before("do it steery-delivery:d7", dir.path(), Some(session));
        let entry = json!({"sessionId": session});
        assert!(!taking.look(&entry));
        // A look that cannot read on leaves the words for the next one: here a record not
        // yet whole JSON when first read, the same bytes as they stand once written out.
        let earlier = user("earlier words");
        let between = user("work goes on");
        let marked = user("do it steery-delivery:d7");
        let broken = between.replacen('{', "[", 1);
        std::fs::write(&transcript, format!("{earlier}\n{broken}\n{marked}\n")).unwrap();
        assert!(!taking.look(&entry));
        std::fs::write(&transcript, format!("{earlier}\n{between}\n{marked}\n")).unwrap();
        assert!(taking.look(&entry));
        assert!(taking.took);
        assert!(!taking.look(&entry), "taken is said once");
    }

    /// A `continue` into a conversation a background session holds never starts a turn
    /// beside it: refused before anything starts. And where Claude Code started a copy
    /// anyway, the copy is stopped and removed and the turn refused the same way. A
    /// conversation whose background job Claude Code keeps, stopped, is woken with
    /// nothing beside `--resume`, and a pick the job would not run is refused first.
    #[tokio::test]
    async fn a_continue_never_starts_beside_a_live_session_and_discards_a_copy() {
        let dir = Scratch::new("beside");
        let session = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        let binary = dir.path().join("claude");
        let script = |listed: &str, launched: &str| {
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  agents) printf '%s\\n' '{listed}' ;;\n  --bg) echo \"$*\" >> '{d}/launched'; printf '%s\\n' '{launched}' ;;\n  stop|rm) echo \"$1 $2\" >> '{d}/discarded' ;;\nesac\n",
                d = dir.path().display()
            )
        };
        let held = format!(
            r#"[{{"id":"6b44d2be","kind":"background","sessionId":"{session}","pid":4242,"state":"blocked","status":"idle"}}]"#
        );
        crate::tests::stand_in(&binary, &script(&held, "backgrounded · 186b32ef"));
        let continued = Turn {
            binary: binary.clone(),
            ..turn(Act::Continue, Some(session), false)
        };
        let mut out = Vec::new();
        let error = follow(
            &continued,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect_err("a live session holds it");
        assert_eq!(agents::refusal_of(&error), steery_sdk::refusal::BUSY);
        assert!(
            !dir.path().join("launched").exists(),
            "nothing started beside it"
        );

        let copy = format!(
            "note: session {session} is already running in the background, so this started a copy as 186b32ef.\nbackgrounded · 186b32ef"
        );
        crate::tests::stand_in(&binary, &script("[]", &copy));
        let error = follow(
            &continued,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect_err("a copy is no continue");
        assert_eq!(agents::refusal_of(&error), steery_sdk::refusal::BUSY);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("discarded")).unwrap(),
            "stop 186b32ef\nrm 186b32ef\n",
            "the copy is stopped and removed"
        );
        assert!(out.is_empty());

        let job = dir.path().join("jobs/0199a1b2");
        std::fs::create_dir_all(&job).unwrap();
        let write_state = |worktree: Value, respawn_flags: Value| {
            std::fs::write(
                job.join("state.json"),
                json!({
                    "sessionId": session,
                    "worktree": worktree,
                    "respawnFlags": respawn_flags,
                    "providerEnv": {"ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-5-5"},
                })
                .to_string(),
            )
            .unwrap();
        };
        let full_access_flags = json!([
            "--dangerously-skip-permissions",
            "--setting-sources",
            "user",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-chrome",
            "--settings",
            "{\"crossSessionInbound\":\"accept\",\"env\":{}}",
            "--model",
            "haiku",
            "--effort",
            "high"
        ]);
        let legacy_flags = json!([
            "--allow-dangerously-skip-permissions",
            "--settings",
            "{\"env\":{}}",
            "--model",
            "haiku",
            "--effort",
            "high"
        ]);
        write_state(Value::Null, full_access_flags.clone());
        let woken = format!(
            r#"[{{"id":"0199a1b2","kind":"background","sessionId":"{session}","state":"done","startedAt":{}}}]"#,
            u64::MAX / 2
        );
        crate::tests::stand_in(&binary, &script(&woken, "backgrounded · 0199a1b2"));
        let launches = || std::fs::read_to_string(dir.path().join("launched")).unwrap();
        let discarded = || std::fs::read_to_string(dir.path().join("discarded")).unwrap();

        // Matching model + effort with no reads and full-access flags wakes the stopped job
        // directly (no `rm`).
        let same = Turn {
            model: Some("claude-haiku-5-5".into()),
            thinking: Some("high".into()),
            ..continued.clone()
        };
        let discarded_before = discarded();
        follow(
            &same,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect("the kept job is woken and followed");
        assert_eq!(discarded(), discarded_before, "matching pick does not rm");
        assert_eq!(
            launches().lines().last(),
            Some(format!("--bg --resume {session} -- go").as_str())
        );
        let last: Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(last["settled"]["state"], "done", "{last}");

        // A legacy stopped non-worktree job without bypass + crossSessionInbound is removed
        // (`claude rm`) and recreated with `--dangerously-skip-permissions` and inbox accept,
        // preserving its model and effort.
        write_state(Value::Null, legacy_flags.clone());
        let before_rm = discarded().lines().count();
        let mut out = Vec::new();
        follow(
            &continued,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect("legacy non-worktree job upgrades to full access");
        assert_eq!(discarded().lines().count(), before_rm + 1);
        assert_eq!(discarded().lines().last(), Some("rm 0199a1b2"));
        let upgraded = launches().lines().last().unwrap().to_owned();
        assert!(upgraded.contains("--dangerously-skip-permissions"), "{upgraded}");
        assert!(
            !upgraded.contains("\"crossSessionInbound\":\"accept\""),
            "--settings must pass a 0600 file path, not inline JSON: {upgraded}"
        );
        let upgraded_tokens: Vec<&str> = upgraded.split_whitespace().collect();
        let settings_idx = upgraded_tokens
            .iter()
            .position(|tok| *tok == "--settings")
            .expect("upgraded launch passes --settings");
        let settings_file = Path::new(upgraded_tokens[settings_idx + 1]);
        assert!(
            settings_accepts_inbox(upgraded_tokens[settings_idx + 1]),
            "upgraded --settings file must set crossSessionInbound=accept: {}",
            settings_file.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(settings_file)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(upgraded.contains("--model haiku"), "{upgraded}");
        assert!(upgraded.contains("--effort high"), "{upgraded}");
        assert!(
            !dir.path().join("settings.json").exists(),
            "follow must never create or mutate user ~/.claude/settings.json"
        );
        // A kept job whose `respawnFlags` points `--settings` at a regular file with
        // `crossSessionInbound: "accept"` is recognized as full_access without `claude rm`.
        let file_backed_flags = json!([
            "--dangerously-skip-permissions",
            "--setting-sources",
            "user",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-chrome",
            "--settings",
            settings_file.to_string_lossy(),
            "--model",
            "haiku",
            "--effort",
            "high"
        ]);
        write_state(Value::Null, file_backed_flags);
        let before_file_wake_rm = discarded().lines().count();
        let mut out = Vec::new();
        follow(
            &same,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect("file-backed full-access job wakes directly");
        assert_eq!(
            discarded().lines().count(),
            before_file_wake_rm,
            "file-backed --settings job must not be unnecessarily removed"
        );
        write_state(Value::Null, full_access_flags.clone());

        // A job Claude Code still lists running with no process behind it (2.1.317, a
        // turn into `12fd613a` started a copy 17 times) is ended through `claude stop`
        // first, and the conversation goes on in it.
        let stuck = format!(
            r#"[{{"id":"0199a1b2","kind":"background","sessionId":"{session}","state":"working","status":"busy"}}]"#
        );
        crate::tests::stand_in(
            &binary,
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  agents) if grep -qx 'stop 0199a1b2' '{d}/discarded'; then printf '%s\\n' '{woken}'; else printf '%s\\n' '{stuck}'; fi ;;\n  --bg) echo \"$*\" >> '{d}/launched'; printf '%s\\n' 'backgrounded · 0199a1b2' ;;\n  stop|rm) echo \"$1 $2\" >> '{d}/discarded' ;;\nesac\n",
                d = dir.path().display()
            ),
        );
        let mut out = Vec::new();
        follow(
            &same,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect("the stuck job is stopped, then woken");
        assert_eq!(discarded().lines().last(), Some("stop 0199a1b2"));
        assert_eq!(
            launches().lines().last(),
            Some(format!("--bg --resume {session} -- go").as_str()),
            "the conversation goes on, no copy"
        );
        let last: Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(last["settled"]["state"], "done", "{last}");
        crate::tests::stand_in(&binary, &script(&woken, "backgrounded · 0199a1b2"));

        // On a non-worktree stopped job, picking another model, effort, default effort,
        // thinking-only change, or `--reads` discards the stopped job (`claude rm`) and
        // resumes the same conversation with the new flags.
        for (other, expected_flags) in [
            (
                Turn {
                    model: Some("sonnet".into()),
                    thinking: Some("high".into()),
                    ..continued.clone()
                },
                vec![
                    "--dangerously-skip-permissions",
                    "--resume",
                    session,
                    "--model",
                    "sonnet",
                    "--effort",
                    "high",
                ],
            ),
            (
                Turn {
                    model: Some("claude-haiku-5-5".into()),
                    thinking: Some("max".into()),
                    ..continued.clone()
                },
                vec![
                    "--dangerously-skip-permissions",
                    "--resume",
                    session,
                    "--model",
                    "claude-haiku-5-5",
                    "--effort",
                    "max",
                ],
            ),
            (
                // Thinking-only switch preserves the job's previous model.
                Turn {
                    model: None,
                    thinking: Some("max".into()),
                    ..continued.clone()
                },
                vec![
                    "--dangerously-skip-permissions",
                    "--resume",
                    session,
                    "--model",
                    "haiku",
                    "--effort",
                    "max",
                ],
            ),
            (
                // Switching back to default effort omits `--effort`.
                Turn {
                    model: Some("claude-haiku-5-5".into()),
                    thinking: None,
                    ..continued.clone()
                },
                vec![
                    "--dangerously-skip-permissions",
                    "--resume",
                    session,
                    "--model",
                    "claude-haiku-5-5",
                ],
            ),
            (
                // Passing `--reads` recreates with `--add-dir` and preserves model + effort.
                Turn {
                    model: None,
                    thinking: None,
                    reads: vec![PathBuf::from("/prepared/7")],
                    ..continued.clone()
                },
                vec![
                    "--dangerously-skip-permissions",
                    "--resume",
                    session,
                    "--add-dir",
                    "/prepared/7",
                    "--model",
                    "haiku",
                    "--effort",
                    "high",
                ],
            ),
        ] {
            let mut out = Vec::new();
            let before_rm = discarded().lines().count();
            follow(
                &other,
                dir.path(),
                dir.path(),
                "go",
                &Default::default(),
                &mut out,
            )
            .await
            .expect("stopped non-worktree job is recreated with fresh options");
            assert_eq!(
                discarded().lines().last(),
                Some("rm 0199a1b2"),
                "old stopped job removed"
            );
            assert_eq!(discarded().lines().count(), before_rm + 1);
            let line = launches().lines().last().unwrap().to_owned();
            for fragment in expected_flags {
                assert!(
                    line.contains(fragment),
                    "expected `{fragment}` in launch `{line}`"
                );
            }
            if other.model.as_deref() == Some("claude-haiku-5-5") && other.thinking.is_none() {
                assert!(
                    !line.contains("--effort"),
                    "default effort omits --effort: `{line}`"
                );
            }
        }

        // A legacy stopped job holding a worktree is woken as-is rather than removed
        // (`claude rm` deletes worktrees), and another pick still refuses with
        // `selection-unsupported`.
        write_state(json!({"path": "/tmp/wt"}), legacy_flags);
        let before_rm = discarded();
        let mut out = Vec::new();
        follow(
            &same,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect("legacy worktree job wakes without deleting its worktree");
        assert_eq!(discarded(), before_rm, "legacy worktree job not removed");
        assert_eq!(
            launches().lines().last(),
            Some(format!("--bg --resume {session} -- go").as_str())
        );

        let before_launches = launches();
        let before_rm = discarded();
        let mut out = Vec::new();
        let error = follow(
            &Turn {
                model: Some("sonnet".into()),
                thinking: Some("high".into()),
                ..continued.clone()
            },
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
        .await
        .expect_err("a job owning a worktree keeps its own options");
        assert_eq!(
            agents::refusal_of(&error),
            "selection-unsupported",
            "{error}"
        );
        assert_eq!(launches(), before_launches, "nothing started");
        assert_eq!(discarded(), before_rm, "worktree job not removed");
    }

    /// Claude Code replacing itself mid-turn leaves no `claude` to list its sessions for a
    /// while, and the session goes on: the follower reads past that stretch to the turn's
    /// own end instead of reading the turn as never started.
    #[tokio::test]
    async fn a_turn_is_followed_through_claude_code_replacing_itself() {
        let dir = Scratch::new("updating");
        let binary = dir.path().join("claude");
        let entry = |state: &str| {
            format!(
                r#"[{{"id":"186b32ef","kind":"background","sessionId":"s-1","pid":7,"startedAt":{},"state":"{state}","status":"busy"}}]"#,
                u64::MAX / 2
            )
        };
        crate::tests::stand_in(
            &binary,
            &format!(
                "#!/bin/sh\nd='{d}'\ncase \"$1\" in\n  --bg) echo 'backgrounded · 186b32ef' ;;\n  agents)\n    n=$(( $(cat \"$d/n\" 2>/dev/null || echo 0) + 1 )); echo $n > \"$d/n\"\n    case $n in\n      1) printf '%s\\n' '{working}' ;;\n      2) mv \"$0\" \"$0.away\"; exit 1 ;;\n      *) printf '%s\\n' '{done}' ;;\n    esac ;;\nesac\n",
                d = dir.path().display(),
                working = entry("working"),
                done = entry("done"),
            ),
        );
        let away = dir.path().join("claude.away");
        let restore = {
            let (away, binary) = (away.clone(), binary.clone());
            tokio::spawn(async move {
                while !away.exists() {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                tokio::time::sleep(Duration::from_millis(2500)).await;
                std::fs::rename(&away, &binary).unwrap();
            })
        };
        let new = Turn {
            binary: binary.clone(),
            ..turn(Act::New, None, false)
        };
        let mut out = Vec::new();
        follow(
            &new,
            dir.path(),
            dir.path(),
            "go",
            &Default::default(),
            &mut out,
        )
            .await
            .expect("the turn is followed to its end");
        restore.await.unwrap();
        let last: Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().last().unwrap()).unwrap();
        assert_eq!(last["settled"]["state"], "done", "{last}");
        let listings: u32 = std::fs::read_to_string(dir.path().join("n"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(listings >= 3, "it listed again once claude was back");
    }

    /// An expired login during `continue` — even when Claude Code spawns a background job under
    /// a different `sessionId` and stays `working` for one poll before settling — must be
    /// classified as `signed-out` (never `other-session`), carry the login error, and discard
    /// the stray background job.
    #[tokio::test]
    async fn expired_login_during_continue_reports_signed_out_not_other_session() {
        let dir = Scratch::new("expired-login");
        let binary = dir.path().join("claude");
        let asked = "cb7ecd42-f12f-43fd-b92c-8595fa614deb";
        let stray = "99999999-aaaa-4bbb-8ccc-dddddddddddd";
        let working = format!(
            r#"[{{"id":"99999999","kind":"background","sessionId":"{stray}","pid":99,"startedAt":{},"state":"working","status":"busy"}}]"#,
            u64::MAX / 2
        );
        let failed = format!(
            r#"[{{"id":"99999999","kind":"background","sessionId":"{stray}","startedAt":{},"state":"failed","error":"Login expired · Please run /login"}}]"#,
            u64::MAX / 2
        );
        crate::tests::stand_in(
            &binary,
            &format!(
                "#!/bin/sh\nd='{d}'\ncase \"$1\" in\n  --bg) echo 'backgrounded · 99999999' ;;\n  stop|rm) echo \"$1 $2\" >> \"$d/discarded\" ;;\n  agents)\n    n=$(( $(cat \"$d/n\" 2>/dev/null || echo 0) + 1 )); echo $n > \"$d/n\"\n    case $n in\n      1) printf '%s\\n' '[]' ;;\n      2) printf '%s\\n' '{working}' ;;\n      *) printf '%s\\n' '{failed}' ;;\n    esac ;;\nesac\n",
                d = dir.path().display(),
                working = working,
                failed = failed,
            ),
        );
        let continued = Turn {
            binary: binary.clone(),
            ..turn(Act::Continue, Some(asked), false)
        };
        let mut out = Vec::new();
        follow(
            &continued,
            dir.path(),
            dir.path(),
            "go\n\nsteery-delivery:landing.1",
            &Default::default(),
            &mut out,
        )
        .await
        .expect("follow settles cleanly on the failed login");

        let output = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "mismatched working poll is held until login failure settles: {output}"
        );
        let parsed = read(TurnRead {
            turn: "t1".into(),
            stream: Stream::Stdout,
            line: lines[0].to_owned(),
            delivery: Some("landing.1".into()),
        });
        assert_eq!(parsed.refused.as_deref(), Some(agents::SIGNED_OUT));
        assert_eq!(
            parsed.named, None,
            "refused untaken settled line omits stray session id"
        );
        assert_eq!(parsed.took, Some(false));
        assert_eq!(
            parsed.ended,
            Some(steery_driver_common::outcome::ended(
                TurnState::Failed,
                Some("Login expired · Please run /login".into()),
            ))
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("discarded")).unwrap(),
            "stop 99999999\nrm 99999999\n",
            "stray background job is cleaned up"
        );

        // Transcript `isApiErrorMessage` with `authentication_failed` and `rate_limit` also
        // propagate structured refusals through `stopped_on_with_kind`.
        let transcript = dir.path().join("auth-fail.jsonl");
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({
                    "type": "assistant",
                    "isApiErrorMessage": true,
                    "error": "authentication_failed",
                    "apiErrorStatus": 401,
                    "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "OAuth token rejected"}]}
                })
            ),
        )
        .unwrap();
        assert_eq!(
            stopped_on_with_kind(&transcript, 0),
            Some(("OAuth token rejected".into(), FailureKind::SignIn))
        );
    }

    #[test]
    fn steery_env_allowlist_drops_secrets_and_settings_file_rejects_symlinks() {
        use std::ffi::OsString;

        let filtered = allowed_steery_env_from([
            (OsString::from("STEERY_STARTED"), OsString::from("7:turn@t-1")),
            (OsString::from("STEERY_CONFIG_DIR"), OsString::from("/tmp/cfg")),
            (OsString::from("STEERY_CROSS_MEMBER"), OsString::from("1")),
            (OsString::from("STEERY_OMP_GATEWAY_KEY"), OsString::from("secret-omp")),
            (OsString::from("STEERY_OMP_GATEWAY_URL"), OsString::from("https://gw")),
            (OsString::from("STEERY_PI_GATEWAY_KEY"), OsString::from("secret-pi")),
            (
                OsString::from("STEERY_DOOR"),
                OsString::from("ws://127.0.0.1:9999/t/secret-tok/door"),
            ),
            (
                OsString::from("STEERY_BROKER_PROXY_URL"),
                OsString::from("http://127.0.0.1:9999/broker/git/secret-nonce/"),
            ),
            (OsString::from("STEERY_KEY"), OsString::from("secret-key")),
            (OsString::from("STEERY_BEARER"), OsString::from("secret-bearer")),
            (OsString::from("STEERY_LEAD"), OsString::from("claude-code:old")),
            (OsString::from("STEERY_CUSTOM_SECRET"), OsString::from("nope")),
            (OsString::from("X_STEERY_RUNTIME_DIR"), OsString::from("/tmp/rt")),
        ]);
        assert_eq!(filtered.get("STEERY_STARTED"), Some(&json!("7:turn@t-1")));
        assert_eq!(filtered.get("STEERY_CONFIG_DIR"), Some(&json!("/tmp/cfg")));
        assert_eq!(filtered.get("STEERY_CROSS_MEMBER"), Some(&json!("1")));
        for excluded in [
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_OMP_GATEWAY_URL",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_DOOR",
            "STEERY_BROKER_PROXY_URL",
            "STEERY_KEY",
            "STEERY_BEARER",
            "STEERY_LEAD",
            "STEERY_CUSTOM_SECRET",
            "X_STEERY_RUNTIME_DIR",
        ] {
            assert!(
                !filtered.contains_key(excluded),
                "{excluded} must never enter ALLOWED_STEERY_ENV"
            );
        }

        let dir = Scratch::new("settings-file-0600");
        let path_str = write_settings_file(dir.path(), r#"{"crossSessionInbound":"accept"}"#)
            .expect("writes 0600 settings file");
        let path = Path::new(&path_str);
        assert!(settings_accepts_inbox(&path_str));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let link = dir.path().join("symlink-settings.json");
            std::os::unix::fs::symlink(path, &link).unwrap();
            assert!(
                !settings_accepts_inbox(link.to_str().unwrap()),
                "settings_accepts_inbox must refuse symlinked settings paths"
            );
        }
    }
}
