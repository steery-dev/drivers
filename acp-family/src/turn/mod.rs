//! A turn of an ACP harness (Gemini CLI, Antigravity), run by its driver's own binary in its
//! turn mode: the words on standard input, the harness's own ACP server ([`Host::serves`])
//! spoken to — `session/new`, `session/resume` or `session/load` ([`Opens`]), or
//! `session/fork`, the model and the effort set as
//! the session's config options, then `session/prompt` with the words — every message the
//! harness writes and every request this turn sends it written verbatim to standard output,
//! one a line, and out once the harness has answered each prompt. What runs is the
//! conversation the harness's own clients run: the person's configuration, MCP servers,
//! rules and skills.
//!
//! While the turn runs, more words told on its inbox (a unix socket in the turn's folder) go
//! in as the harness takes words mid-turn ([`Told`]); the caller reads back `heard`. A
//! permission the harness asks for goes to Steery's hook (`--hook`, setup's command line),
//! run as `<hook> session/request_permission` with the request's `params` on standard input:
//! its standard output is the harness's answer ([`hooks`]). Without a hook, or where the hook
//! fails or says nothing, the call is rejected, as no person is at the harness to ask. Once
//! the harness runs nothing more of the session, the turn runs `<hook> session/prompt`:
//! words on its standard output go in as one more `session/prompt`, and the turn goes on.
//! SIGTERM or SIGINT cancels the turn (`session/cancel`), so the harness ends its message as
//! aborted instead of leaving it unfinished, and every permission still asked is answered
//! cancelled; a second signal ends the turn at once. A request the harness refuses before
//! the words go in is the one line `<refusal word>: <the harness's line>` on standard error,
//! and the turn fails. A harness that answers a prompt `end_turn` on a failure it says only
//! in its message's words ([`Host::failed`]) has the turn write one line of its own after
//! that answer, `{"failed": "<the harness's line>"}`, and tell the hook at the end.

pub mod door;
pub mod drive;
pub mod hooks;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixDatagram as StdUnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use steery_driver_common::kernel;
use steery_sdk::refusal;
use steery_sdk::start::{AsyncChild as Child, Command, Stdio};
use steery_sdk::wire::harness::{BareTools, HEARD};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::pipe::{Receiver as ChildStdout, Sender as ChildStdin};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

use crate::Harness;
use hooks::{ASKS_WAITS, ENDED, ENDED_WAITS, PERMISSION};

/// How long a caller at the inbox has to finish writing its words.
const WORDS_WITHIN: Duration = Duration::from_secs(10);

/// How long the harness has to answer a cancel before the turn ends without its answer.
const CANCELLED_WITHIN: Duration = Duration::from_secs(15);

/// How long the harness has to end once its standard input closes before SIGTERM, and then
/// after SIGTERM before SIGKILL: together well inside the runtime's 3 s graceful stop window so
/// the driver always reaps its child process group and flushes stderr before the runtime SIGKILLs.
const CLOSED_STDIN_WITHIN: Duration = Duration::from_secs(1);
const CLOSED_TERM_WITHIN: Duration = Duration::from_secs(1);

/// How many non-empty lines of the harness ACP server's stderr are kept in memory for failure
/// diagnostics, and the maximum characters kept per line.
const STDERR_LINES: usize = 16;
const STDERR_LINE_MAX: usize = 512;

/// How long an EOF on ACP stdout waits for the stderr drain task to capture the child's final
/// error line before formatting the failure.
const STDERR_FLUSH: Duration = Duration::from_millis(50);

/// Bounded ring buffer of recent non-empty stderr lines from the child ACP server.
#[derive(Clone, Default)]
struct StderrTail {
    lines: Arc<Mutex<VecDeque<String>>>,
}

impl StderrTail {
    fn push(&self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let line: String = trimmed.chars().take(STDERR_LINE_MAX).collect();
        let mut lines = self
            .lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lines.len() >= STDERR_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    fn last(&self) -> Option<String> {
        self.lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .back()
            .cloned()
    }
}

/// How words told on the inbox go into the harness mid-turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told {
    /// As one more `session/prompt` while one runs, which the harness takes without refusing
    /// it. Antigravity (1.5.21, measured 2026-12-01) folds it into the running turn at its
    /// next step: it answers the older prompt at once, `end_turn` with no usage, and the newer
    /// one when the turn ends. The caller hears `heard` at once, and the turn runs on.
    Prompt,
    /// As one prompt once the harness has answered every prompt: it refuses a second prompt
    /// while one runs, and has no stable way to steer words into the running turn. The
    /// caller hears nothing until they went in, so the runtime reads them as handed over and
    /// not yet in, and force-steers them once their grace passed. A turn cancelled before
    /// then puts nothing more in.
    After,
}

/// How a continue opens the conversation it goes on with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opens {
    /// `session/resume`: the harness answers without the history.
    Resume,
    /// `session/load`: the harness replays the whole history as `session/update`
    /// notifications before it answers. The replay stays off standard output, where it would
    /// read as the turn answering.
    Load,
}

/// Harness hook lifecycle signal delivered from a turn's isolated hooks to the kept door copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LifecycleEvent {
    /// A model invocation began (`PreInvocation`) for `session`.
    Invoked { session: String },
    /// A planner loop stopped (`Stop`) for `session`. When `fully_idle` is false, non-daemon
    /// background tasks or sub-agents remain running and will wake the session again.
    Stopped { session: String, fully_idle: bool },
}

/// Owned Unix datagram socket receiving [`LifecycleEvent`] datagrams from per-turn hooks.
/// Removes its socket file on drop via [`LifecycleGuard`].
#[derive(Debug)]
pub struct LifecycleSocket {
    socket: StdUnixDatagram,
    guard: LifecycleGuard,
}

impl LifecycleSocket {
    /// Bind a fresh `0600` non-blocking datagram socket under a short temp path (well below the
    /// macOS 104-byte `sun_path` limit).
    pub fn bind() -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("st-lc-{}-{seq}.sock", std::process::id());
        let mut path = std::env::temp_dir().join(&name);
        if path.as_os_str().len() >= 96 {
            path = PathBuf::from("/tmp").join(&name);
        }
        let _ = std::fs::remove_file(&path);
        let socket = StdUnixDatagram::bind(&path)?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            guard: LifecycleGuard { path },
        })
    }

    pub fn path(&self) -> &Path {
        &self.guard.path
    }

    /// Convert the underlying socket into a Tokio async datagram socket while keeping the RAII
    /// unlink guard alive until dropped.
    pub fn into_async(self) -> std::io::Result<(tokio::net::UnixDatagram, LifecycleGuard)> {
        let Self { socket, guard } = self;
        let async_sock = tokio::net::UnixDatagram::from_std(socket)?;
        Ok((async_sock, guard))
    }
}

/// Unlinks the [`LifecycleSocket`] path once dropped.
#[derive(Debug)]
pub struct LifecycleGuard {
    path: PathBuf,
}

impl Drop for LifecycleGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Maximum hook stdin bytes read by [`hook_signal`].
const HOOK_SIGNAL_MAX: u64 = 65_536;

/// Parse a harness hook stdin JSON document and send one [`LifecycleEvent`] datagram to `sock`.
/// Never fails loudly or writes stdout: hook signals are strictly best-effort observers.
pub fn send_hook_signal(sock: &Path, event: &str, stdin: &str) -> bool {
    let Ok(doc) = serde_json::from_str::<Value>(stdin) else {
        return false;
    };
    let Some(session) = doc
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
    else {
        return false;
    };
    let payload = match event {
        "PreInvocation" => LifecycleEvent::Invoked { session },
        "Stop" => LifecycleEvent::Stopped {
            session,
            fully_idle: doc
                .get("fullyIdle")
                .and_then(Value::as_bool)
                .unwrap_or(true),
        },
        _ => return false,
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return false;
    };
    let Ok(tx) = StdUnixDatagram::unbound() else {
        return false;
    };
    let _ = tx.set_nonblocking(true);
    tx.send_to(&bytes, sock).is_ok()
}

/// Entry point for `<driver> hook-signal <sock> <event>`.
pub fn hook_signal(mut args: impl Iterator<Item = String>) {
    let (Some(sock), Some(event)) = (args.next(), args.next()) else {
        return;
    };
    let mut buf = String::new();
    let _ = std::io::stdin()
        .take(HOOK_SIGNAL_MAX)
        .read_to_string(&mut buf);
    let _ = send_hook_signal(Path::new(&sock), &event, &buf);
}

/// Extra CLI arguments and child environment overrides prepared by [`Host::prepare_launch`].
#[derive(Debug, Default)]
pub struct LaunchPrep {
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub lifecycle: Option<LifecycleSocket>,
}

/// What one harness of the family adds to the turn.
pub trait Host {
    /// The harness.
    fn harness(&self) -> Harness;

    /// How words told on the inbox go in.
    fn told(&self) -> Told;

    /// The arguments that start the harness's ACP server.
    fn serves(&self) -> &'static [&'static str] {
        &["acp"]
    }

    /// Arguments starting the ACP server for a bare turn (`Some(tools)`) or a normal turn (`None`).
    fn serves_for(&self, _bare: Option<BareTools>) -> Vec<&'static str> {
        self.serves().to_vec()
    }

    /// Optional per-launch preparation run inside the turn process (with the turn's final
    /// environment and `HOME`), returning extra CLI arguments and child environment overrides
    /// for the ACP server.
    fn prepare_launch(
        &self,
        _asked: &Asked,
        _bare: Option<BareTools>,
    ) -> Result<LaunchPrep, String> {
        Ok(LaunchPrep::default())
    }

    /// Whether this harness reads a bare turn's system prompt natively (for example via an
    /// environment variable) rather than prepending a `<steery kind="context">` block to the
    /// first user message.
    fn native_bare_system(&self) -> bool {
        false
    }

    /// The repeatable flag that grants the ACP server read access to an extra directory
    /// outside `cwd` (`Start.reads`). None where the harness takes no such flag.
    fn read_flag(&self) -> Option<&'static str> {
        None
    }

    /// How a continue opens its conversation.
    fn opens(&self) -> Opens {
        Opens::Resume
    }

    /// The config option that sets the session's thinking level.
    fn thinking(&self) -> &'static str {
        "effort"
    }

    /// The request that sets `option` of the session to `value`: by default, as one of its
    /// config options.
    fn pick(&self, session: &str, option: &str, value: &str) -> (&'static str, Value) {
        (
            "session/set_config_option",
            json!({"sessionId": session, "configId": option, "value": value}),
        )
    }

    /// The tool of a running call, from its ACP `toolCallId` and `tool_call` / `tool_call_update`
    /// notification: by default a clean identifier from its structured fields, title, or `kind`,
    /// never a raw shell command string.
    fn tool(&self, _id: &str, update: &Value) -> String {
        update
            .pointer("/_meta/toolName")
            .or_else(|| update.pointer("/_meta/tool_name"))
            .or_else(|| update.get("toolName"))
            .or_else(|| update.get("name"))
            .or_else(|| update.get("title"))
            .or_else(|| update.get("kind"))
            .and_then(Value::as_str)
            .and_then(clean_tool_name)
            .unwrap_or("other")
            .to_owned()
    }

    /// The harness opened `session` for the turn, before any words go in: a harness whose
    /// store does not tell a driven conversation from a headless one marks it here, and may
    /// return an open lock file kept alive until the turn closes.
    fn opened(&self, _session: &str) -> std::io::Result<Option<std::fs::File>> {
        Ok(None)
    }

    /// Whether the turn asks Steery's hook for words to go on once the harness runs
    /// nothing more of the session: not where the harness runs Steery's own hook at a
    /// turn's end, which makes it go on.
    fn goes_on(&self) -> bool {
        true
    }

    /// The line of a failure that the harness says only as words of its message, where
    /// `text`, one chunk of that message, is one: it answers the prompt `end_turn` all the
    /// same. None where `text` is the agent's own words.
    fn failed(&self, _text: &str) -> Option<String> {
        None
    }
}

/// The key of the line the turn writes after an answer that ended the turn on a failure
/// ([`Host::failed`]).
pub const FAILED: &str = "failed";

/// A clean tool identifier from an ACP field, rejecting raw shell commands or prose titles.
pub(crate) fn clean_tool_name(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let named = trimmed
        .rsplit_once(':')
        .map_or(trimmed, |(_, rest)| rest)
        .trim();
    if named.is_empty() || named.len() > 64 {
        return None;
    }
    named
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .then_some(named)
}

/// What the session said since the turn's newest prompt: the line of a failure said in
/// words ([`Host::failed`]), and whether it said anything else, which makes it no failure.
#[derive(Default)]
struct Answering {
    failed: Option<String>,
    more: bool,
}

impl Answering {
    /// One `session/update` of the session.
    fn hear(&mut self, host: &impl Host, update: &Value) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                let text = update
                    .pointer("/content/text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                match host.failed(text) {
                    Some(line) => {
                        self.failed.get_or_insert(line);
                    }
                    None => self.more |= !text.trim().is_empty(),
                }
            }
            Some("agent_thought_chunk" | "tool_call" | "tool_call_update" | "plan") => {
                self.more = true;
            }
            _ => {}
        }
    }

    /// The failure an `end_turn` answer ended the turn on.
    fn failure(&self) -> Option<&str> {
        self.failed.as_deref().filter(|_| !self.more)
    }
}

/// What a turn is asked to do, as its command line says it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// The harness's executable, whose `acp` the turn speaks to.
    pub binary: PathBuf,
    pub act: String,
    pub id: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub inbox: Option<PathBuf>,
    /// Steery's hook command line, which answers the permissions the harness asks for.
    pub hook: Option<String>,
    /// The address of Steery's plugin door: a turn kept past its words, whose every word
    /// comes through that door ([`door`]).
    pub door: Option<String>,
    /// Steery's config folder holding the `0600` `door-token` file for authenticating `/door`.
    pub steery_config: Option<PathBuf>,
    /// Path to a JSON file holding Steery's ACP `mcpServers` entry, passed on non-bare turns.
    pub mcp: Option<PathBuf>,
    /// Per-turn isolated `--gemini-dir` folder prepared at turn launch time (Antigravity).
    pub gemini_dir: Option<PathBuf>,
    /// Per-turn working directory (`Start.folder`) for isolated turn configs and projected home.
    pub folder: Option<PathBuf>,
    /// Staged `hooks.json` mounted into `gemini_dir/config/hooks.json` on non-bare turns.
    pub hooks_file: Option<PathBuf>,
    /// Extra folders outside `cwd` that the turn may read (`Start.reads`, e.g. handoff
    /// context and source transcripts).
    pub reads: Vec<PathBuf>,
    /// Path to the bare system prompt file written in the turn's folder (`start.bare`).
    pub bare: Option<PathBuf>,
    /// Tool policy for a bare turn (`BareTools::Shell` or `BareTools::None`).
    pub bare_tools: BareTools,
}

impl Asked {
    /// The arguments after `turn`.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![
            "--binary".to_owned(),
            self.binary.to_string_lossy().into_owned(),
            self.act.clone(),
        ];
        args.extend(self.id.clone());
        for (flag, value) in [("--model", &self.model), ("--thinking", &self.thinking)] {
            if let Some(value) = value {
                args.push(flag.into());
                args.push(value.clone());
            }
        }
        if let Some(inbox) = &self.inbox {
            args.push("--inbox".into());
            args.push(inbox.to_string_lossy().into_owned());
        }
        for (flag, value) in [("--hook", &self.hook), ("--door", &self.door)] {
            if let Some(value) = value {
                args.push(flag.into());
                args.push(value.clone());
            }
        }
        if let Some(config) = &self.steery_config {
            args.push("--steery-config".into());
            args.push(config.to_string_lossy().into_owned());
        }
        if let Some(mcp) = &self.mcp {
            args.push("--mcp".into());
            args.push(mcp.to_string_lossy().into_owned());
        }
        if let Some(dir) = &self.gemini_dir {
            args.push("--gemini-dir".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        if let Some(dir) = &self.folder {
            args.push("--folder".into());
            args.push(dir.to_string_lossy().into_owned());
        }
        if let Some(hooks) = &self.hooks_file {
            args.push("--hooks-file".into());
            args.push(hooks.to_string_lossy().into_owned());
        }
        for folder in &self.reads {
            args.push("--reads".into());
            args.push(folder.to_string_lossy().into_owned());
        }
        if let Some(bare) = &self.bare {
            args.push("--bare".into());
            args.push(bare.to_string_lossy().into_owned());
            if self.bare_tools == BareTools::None {
                args.push("--bare-tools".into());
                args.push("none".into());
            }
        }
        args
    }

    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut asked = Self::default();
        while let Some(arg) = args.next() {
            let mut value = |flag: &str| args.next().ok_or(format!("{flag} needs a value"));
            match arg.as_str() {
                "--binary" => asked.binary = PathBuf::from(value("--binary")?),
                "--model" => asked.model = Some(value("--model")?),
                "--thinking" => asked.thinking = Some(value("--thinking")?),
                "--inbox" => asked.inbox = Some(PathBuf::from(value("--inbox")?)),
                "--hook" => asked.hook = Some(value("--hook")?),
                "--door" => asked.door = Some(value("--door")?),
                "--steery-config" => {
                    asked.steery_config = Some(PathBuf::from(value("--steery-config")?))
                }
                "--mcp" => asked.mcp = Some(PathBuf::from(value("--mcp")?)),
                "--gemini-dir" => asked.gemini_dir = Some(PathBuf::from(value("--gemini-dir")?)),
                "--folder" => asked.folder = Some(PathBuf::from(value("--folder")?)),
                "--hooks-file" => asked.hooks_file = Some(PathBuf::from(value("--hooks-file")?)),
                "--reads" => asked.reads.push(PathBuf::from(value("--reads")?)),
                "--bare" => asked.bare = Some(PathBuf::from(value("--bare")?)),
                "--bare-tools" => {
                    asked.bare_tools = match value("--bare-tools")?.as_str() {
                        "shell" => BareTools::Shell,
                        "none" => BareTools::None,
                        other => return Err(format!("unexpected --bare-tools {other}")),
                    };
                }
                _ if asked.act.is_empty() => asked.act = arg,
                _ if asked.id.is_none() => asked.id = Some(arg),
                other => return Err(format!("unexpected argument {other}")),
            }
        }
        let named = asked.id.is_some();
        let fits = match asked.act.as_str() {
            "new" => !named,
            "continue" | "fork" => named,
            _ => false,
        };
        if asked.binary.as_os_str().is_empty() || !fits {
            return Err(
                "usage: turn --binary <binary> <new | continue <id> | fork <id>> \
                        [--model m] [--thinking t] [--inbox path] [--hook command] [--door url] \
                        [--reads path]..."
                    .into(),
            );
        }
        Ok(asked)
    }
}

/// The turn mode's entry: run the turn its arguments ask for, and say on standard error why
/// it failed.
pub async fn main(host: impl Host, args: impl Iterator<Item = String>) -> std::io::Result<()> {
    let outcome = match Asked::parse(args) {
        Ok(asked) if asked.door.is_some() => door::keep(&host, asked).await,
        Ok(asked) => run(&host, asked).await,
        Err(usage) => Err(format!("{}: {usage}", refusal::START_FAILED)),
    };
    if let Err(line) = outcome {
        eprintln!("{line}");
        std::process::exit(1);
    }
    Ok(())
}

/// Open the conversation the turn acts on in the harness's ACP server, its model and
/// thinking set: the session's id, the harness's answer that opened it, and any liveness lock
/// file the host holds until the turn closes.
async fn open(
    host: &impl Host,
    asked: &Asked,
    acp: &mut Acp,
    cwd: &Path,
) -> Result<(String, Value, Option<std::fs::File>), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", refusal::START_FAILED);
    let label = host.harness().label();
    let initialized = acp
        .call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await?;
    let cwd = cwd.to_string_lossy();
    let mcp_servers = match &asked.bare {
        None => {
            let harness = host.harness().id();
            let session_id = asked.id.as_deref().filter(|_| asked.act == "continue");
            let scoped = isolated_acp_mcp_server(harness, session_id)
                .map_err(|why| format!("{}: {why}", refusal::START_FAILED))?;
            scoped
                .or_else(|| {
                    let mut server = asked
                        .mcp
                        .as_deref()
                        .and_then(|path| std::fs::read_to_string(path).ok())
                        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())?;
                    if let Some(obj) = server.as_object_mut() {
                        steery_driver_common::mcp::apply_session_headers_list(
                            obj, harness, session_id,
                        );
                    }
                    Some(server)
                })
                .map(|server| json!([server]))
                .unwrap_or_else(|| json!([]))
        }
        Some(_) => json!([]),
    };
    let (session, mut opened) = match (asked.act.as_str(), asked.id.as_deref()) {
        ("continue", Some(id)) => {
            let params = json!({"sessionId": id, "cwd": cwd, "mcpServers": mcp_servers});
            let opened = match host.opens() {
                Opens::Resume => match acp.call("session/resume", params.clone()).await {
                    Ok(opened) => opened,
                    Err(resume_err) if should_fallback_to_load(&resume_err) => {
                        acp.replaying = true;
                        let loaded = acp.call("session/load", params).await;
                        acp.replaying = false;
                        match loaded {
                            Ok(opened) => opened,
                            Err(load_err) => return Err(classify_missing_session(load_err)),
                        }
                    }
                    Err(resume_err) => return Err(classify_missing_session(resume_err)),
                },
                Opens::Load => {
                    acp.replaying = true;
                    let loaded = acp.call("session/load", params).await;
                    acp.replaying = false;
                    match loaded {
                        Ok(opened) => opened,
                        Err(load_err) => return Err(classify_missing_session(load_err)),
                    }
                }
            };
            (id.to_owned(), opened)
        }
        (act, id) => {
            let (method, params) = match id {
                Some(id) => (
                    "session/fork",
                    json!({"sessionId": id, "cwd": cwd, "mcpServers": mcp_servers}),
                ),
                None => ("session/new", json!({"cwd": cwd, "mcpServers": mcp_servers})),
            };
            if id.is_some()
                && !initialized
                    .pointer("/agentCapabilities/sessionCapabilities/fork")
                    .is_some_and(Value::is_object)
            {
                return Err(format!("{}: {label} offers no fork", refusal::ACT_UNSUPPORTED));
            }
            let opened = match acp.call(method, params).await {
                Err(error) if id.is_some() => return Err(classify_missing_session(error)),
                result => result?,
            };
            let session = opened
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| format!("{}: {label}'s {act} named no session", refusal::UNCLASSIFIED))?;
            if id == Some(session.as_str()) {
                return Err(format!("{}: {label} returned the original session for a fork", refusal::UNCLASSIFIED));
            }
            (session, opened)
        }
    };
    let lock = host.opened(&session).map_err(failed)?;
    if asked.model.is_some() && missing_model_catalog(&opened) {
        return Err(format!(
            "{}: {label} opened the session without a model catalog",
            refusal::UNAVAILABLE
        ));
    }
    let thinking_option = host.thinking();
    let (has_config_models, offered_models) = offered_models_of(&opened);
    let (picked_model, picked_thinking) = normalize_joined_model(
        has_config_models,
        &offered_models,
        asked.model.clone(),
        asked.thinking.clone(),
    );
    if let Some(model) = picked_model.as_deref()
        && !offered_models.is_empty()
        && !offered_models.iter().any(|known| known == model)
    {
        return Err(format!(
            "{}: {label} lists no model {model}",
            refusal::MODEL_MISSING
        ));
    }
    for (option, value) in [("model", &picked_model), (thinking_option, &picked_thinking)] {
        if let Some(value) = value {
            if option == thinking_option && has_config_models {
                let offered_thinking = option_values(config_option_entry(&opened, thinking_option));
                if !offered_thinking.is_empty()
                    && !offered_thinking.iter().any(|known| known == value)
                {
                    let active_model = picked_model
                        .as_deref()
                        .or_else(|| current_option(&opened, "model"))
                        .unwrap_or("model");
                    return Err(format!(
                        "{}: {label}'s {active_model} has no thinking level {value}",
                        refusal::SELECTION_UNSUPPORTED
                    ));
                }
            }
            if current_option(&opened, option) == Some(value.as_str()) {
                continue;
            }
            let preserve_thinking = (option == "model" && picked_thinking.is_none())
                .then(|| current_option(&opened, thinking_option).map(str::to_owned))
                .flatten();
            let (method, params) = host.pick(&session, option, value);
            let set = acp.call(method, params).await?;
            if let Some(options) = set.get("configOptions") {
                opened["configOptions"] = options.clone();
                verify_set_option(label, option, value, &opened)?;
            } else if option == "model" && opened.pointer("/models/currentModelId").is_some() {
                opened["models"]["currentModelId"] = json!(value);
            }
            // Preserve the session's active thinking level across a model-only switch on
            // open() when the new model reset thinking to a different default while still
            // offering the prior level (matching live door Ask::Pick).
            if let Some(prev) = preserve_thinking
                && current_option(&opened, thinking_option) != Some(prev.as_str())
                && option_values(config_option_entry(&opened, thinking_option)).contains(&prev)
            {
                let (method, params) = host.pick(&session, thinking_option, &prev);
                let restored = acp.call(method, params).await?;
                if let Some(options) = restored.get("configOptions") {
                    opened["configOptions"] = options.clone();
                    verify_set_option(label, thinking_option, &prev, &opened)?;
                }
            }
        }
    }
    Ok((session, opened, lock))
}

/// Extract the live offered model IDs from an ACP session-open response (`configOptions`
/// `model` entry or legacy `models.availableModels`), returning `(uses_config_options, ids)`.
fn offered_models_of(opened: &Value) -> (bool, Vec<String>) {
    if let Some(entry) = config_option_entry(opened, "model") {
        return (true, option_values(Some(entry)));
    }
    let legacy = opened
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    model
                        .get("modelId")
                        .and_then(Value::as_str)
                        .or_else(|| model.as_str())
                        .map(str::to_owned)
                })
                .collect()
        })
        .unwrap_or_default();
    (false, legacy)
}

/// Normalize a joined model name like `gemini-4-carbon-low` against live `configOptions`
/// base models when the host had no cached list pre-mount.
fn normalize_joined_model(
    has_config_models: bool,
    offered: &[String],
    model: Option<String>,
    thinking: Option<String>,
) -> (Option<String>, Option<String>) {
    let Some(named) = model else {
        return (None, thinking);
    };
    if !has_config_models || offered.is_empty() || offered.contains(&named) {
        return (Some(named), thinking);
    }
    let split = offered
        .iter()
        .filter_map(|known| {
            let level = named.strip_prefix(known.as_str())?.strip_prefix('-')?;
            (!level.is_empty()).then(|| (known.clone(), level.to_owned()))
        })
        .max_by_key(|(known, _)| known.len());
    match split {
        Some((base, level)) => (Some(base), thinking.or(Some(level))),
        None => (Some(named), thinking),
    }
}

/// Refuse when ACP's `session/set_config_option` returns `configOptions` whose active value
/// silently ignored or clamped the requested model or thinking level.
pub(super) fn verify_set_option(
    label: &str,
    option: &str,
    expected: &str,
    opened: &Value,
) -> Result<(), String> {
    if let Some(actual) = current_option(opened, option)
        && actual != expected
    {
        let word = if option == "model" {
            refusal::MODEL_MISSING
        } else {
            refusal::SELECTION_UNSUPPORTED
        };
        return Err(format!(
            "{word}: {label} kept {option} at {actual} instead of {expected}"
        ));
    }
    Ok(())
}

/// Whether an ACP session open response exposes session metadata (`configOptions` or `models`)
/// yet loaded no models at all — as Antigravity 1.6.3 does when its backend model-catalog fetch
/// fails during `session/new` and returns only `mode` in `configOptions`. Sending
/// `session/set_config_option` for `model` into such a session fails with `Unknown model ID`,
/// falsely classifying a transient catalog outage as `model-missing`.
pub(super) fn missing_model_catalog(opened: &Value) -> bool {
    let config_options = opened.get("configOptions").and_then(Value::as_array);
    let models_obj = opened.get("models").and_then(Value::as_object);
    if config_options.is_none() && models_obj.is_none() {
        return false;
    }
    let config_has_models = config_options.is_some_and(|options| {
        options.iter().any(|entry| {
            let is_model = entry.get("id").and_then(Value::as_str) == Some("model")
                || entry.get("category").and_then(Value::as_str) == Some("model");
            if !is_model {
                return false;
            }
            let has_current = entry
                .get("currentValue")
                .and_then(Value::as_str)
                .is_some_and(|v| !v.is_empty());
            let has_options = entry
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|opts| !opts.is_empty());
            has_current || has_options
        })
    });
    let legacy_has_models = opened
        .pointer("/models/currentModelId")
        .and_then(Value::as_str)
        .is_some_and(|v| !v.is_empty())
        || opened
            .pointer("/models/availableModels")
            .and_then(Value::as_array)
            .is_some_and(|models| !models.is_empty());
    !config_has_models && !legacy_has_models
}

/// The current value ACP already selected for `option` on `opened`, if reported.
fn config_option_entry<'a>(opened: &'a Value, option: &str) -> Option<&'a Value> {
    opened.get("configOptions")?.as_array()?.iter().find(|entry| {
        entry.get("id").and_then(Value::as_str) == Some(option)
            || (option == "model"
                && entry.get("category").and_then(Value::as_str) == Some("model"))
    })
}

pub(super) fn option_values(option: Option<&Value>) -> Vec<String> {
    let mut values = Vec::new();
    let Some(entries) = option
        .and_then(|option| option.get("options"))
        .and_then(Value::as_array)
    else {
        return values;
    };
    for entry in entries {
        if let Some(value) = entry.get("value").and_then(Value::as_str) {
            values.push(value.to_owned());
        } else if let Some(group) = entry.get("options").and_then(Value::as_array) {
            for item in group {
                if let Some(value) = item.get("value").and_then(Value::as_str) {
                    values.push(value.to_owned());
                }
            }
        }
    }
    values
}

fn current_option<'a>(opened: &'a Value, option: &str) -> Option<&'a str> {
    if let Some(found) = config_option_entry(opened, option) {
        return found.get("currentValue").and_then(Value::as_str);
    }
    if option == "model" {
        return opened
            .pointer("/models/currentModelId")
            .and_then(Value::as_str);
    }
    None
}

/// Open the conversation in the harness's ACP server, or stop cleanly if SIGTERM/SIGINT
/// arrives while the harness is still booting (`initialize`, `session/new`, `session/resume`,
/// `session/load`, `session/fork`, or initial model/thinking pick). Without selecting on the
/// installed signal handlers during `open`, SIGTERM is trapped and ignored until SIGKILL,
/// leaving `acp.close()` unrun and stderr empty.
async fn open_or_stop(
    host: &impl Host,
    asked: &Asked,
    acp: &mut Acp,
    cwd: &Path,
    terms: &mut tokio::signal::unix::Signal,
    interrupts: &mut tokio::signal::unix::Signal,
) -> Result<(String, Value, Option<std::fs::File>), String> {
    let opened = tokio::select! {
        opened = open(host, asked, acp, cwd) => Some(opened),
        _ = terms.recv() => None,
        _ = interrupts.recv() => None,
    };
    match opened {
        Some(result) => result,
        None => {
            let label = host.harness().label();
            let base = match acp.stage.as_deref() {
                Some(stage) => format!(
                    "{}: stopped while {label} waited on {stage}",
                    refusal::START_FAILED
                ),
                None => format!(
                    "{}: stopped while {label} was starting",
                    refusal::START_FAILED
                ),
            };
            Err(acp.note_stderr(base))
        }
    }
}

/// Wrap a bare turn's system prompt in a `<steery kind="context">` block before `words` so
/// harnesses without a native system-prompt channel receive the instructions while Steery's
/// witness strips the block (`steery_types::said::without_context`) when reading transcripts back.
/// Escapes `<steery`, `</steery`, and pre-escaped `&lt;steery` identically to `steery_types::said`.
pub(crate) fn wrap_bare_system(system: &str, words: &str) -> String {
    let system = system.trim();
    if system.is_empty() {
        return words.to_owned();
    }
    let mut block = String::with_capacity(system.len() + 40);
    block.push_str("<steery kind=\"context\">\n");
    escape_steery_tags(&mut block, system);
    block.push_str("\n</steery>");
    let words = words.trim();
    if words.is_empty() {
        block
    } else {
        format!("{block}\n\n{words}")
    }
}

/// Escape `<steery`, `</steery`, and already-escaped `&amp;*lt;/?steery` matching
/// `steery_types::said::block`.
fn escape_steery_tags(out: &mut String, text: &str) {
    let mut copied = 0;
    for (at, c) in text.match_indices(['<', '&']) {
        let rest = &text[at..];
        let with = match c {
            "<" if rest.starts_with("<steery") || rest.starts_with("</steery") => "&lt;",
            "&" if is_escaped_steery_tag(&rest[1..]) => "&amp;",
            _ => continue,
        };
        out.push_str(&text[copied..at]);
        out.push_str(with);
        copied = at + 1;
    }
    out.push_str(&text[copied..]);
}

fn is_escaped_steery_tag(mut after: &str) -> bool {
    while let Some(inner) = after.strip_prefix("amp;") {
        after = inner;
    }
    after
        .strip_prefix("lt;")
        .is_some_and(|tag| tag.strip_prefix('/').unwrap_or(tag).starts_with("steery"))
}

/// Run one turn; the error is the line for standard error.
async fn run(host: &impl Host, asked: Asked) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("{}: {e}", refusal::START_FAILED);
    let mut words = String::new();
    tokio::io::stdin()
        .read_to_string(&mut words)
        .await
        .map_err(failed)?;
    let cwd = std::env::current_dir().map_err(failed)?;
    let mut terms = signal(SignalKind::terminate()).map_err(failed)?;
    let mut interrupts = signal(SignalKind::interrupt()).map_err(failed)?;
    let bare_mode = asked.bare.as_ref().map(|_| asked.bare_tools);
    let no_tools = bare_mode == Some(BareTools::None);
    if !host.native_bare_system()
        && asked.act == "new"
        && let Some(path) = &asked.bare
        && let Ok(system) = std::fs::read_to_string(path)
        && !system.trim().is_empty()
    {
        words = wrap_bare_system(&system, &words);
    }
    let mut acp = Acp::open(host, &asked, bare_mode)
        .await
        .map_err(failed)?;
    let mut held = None;
    let outcome = async {
        let (session, _, lock) =
            open_or_stop(host, &asked, &mut acp, &cwd, &mut terms, &mut interrupts).await?;
        held = lock;
        // The prompts that wait for the harness's answer, with their words, by their ids.
        let mut prompts = HashMap::from([(acp.prompt(&session, &words).await?, words)]);
        // Bound once the session is named: words heard before that would have no turn to
        // go into. A turn that cannot bind runs with no inbox.
        let heard = asked
            .inbox
            .as_ref()
            .and_then(|path| UnixListener::bind(path).ok());
        // Words that wait to go in as one prompt once the harness answered every prompt, as
        // it takes no second prompt while one runs ([`Told::After`]).
        let mut later: Vec<(String, UnixStream)> = Vec::new();
        let mut cancelled: Option<tokio::time::Instant> = None;
        // The permissions that wait on the hook, indexed by Tokio task id.
        let mut asking = PendingAsks::default();
        // How the harness's answer to the newest prompt says the turn ended, the failure it
        // said only in words, and whether Steery's hook already made the turn go on.
        let mut stopped: Option<String> = None;
        let mut failure: Option<String> = None;
        let mut answering = Answering::default();
        let mut continued = false;
        loop {
        while !prompts.is_empty() || !later.is_empty() {
            if prompts.is_empty() && !later.is_empty() {
                let told = std::mem::take(&mut later);
                let words = told.iter().map(|(words, _)| words.as_str()).collect::<Vec<_>>().join("\n\n");
                // A cancelled turn puts nothing more into the session: the harness ended its
                // message as aborted, and words sent now would start a run nobody stopped
                // (2026-12-01: the words of an answer went in as a prompt straight after the cancel).
                let said = if cancelled.is_some() {
                    "the turn is ending".to_owned()
                } else {
                    match acp.prompt(&session, &words).await {
                        Ok(id) => {
                            prompts.insert(id, words);
                            answering = Answering::default();
                            HEARD.to_owned()
                        }
                        Err(line) => line,
                    }
                };
                for (_, stream) in told {
                    reply(stream, &said).await;
                }
            }
            for request in std::mem::take(&mut acp.asks) {
                let Some(id) = request.get("id").cloned() else {
                    continue;
                };
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                match (&asked.hook, cancelled, no_tools) {
                    (_, _, true) => {
                        let rejection = json!({"outcome": rejected(params.get("options"))});
                        acp.answer(&id, rejection).await?;
                    }
                    (Some(hook), None, false) => {
                        asking.spawn(hook.clone(), id, params);
                    }
                    (None, None, false) => {
                        let rejection = json!({"outcome": rejected(params.get("options"))});
                        acp.answer(&id, rejection).await?;
                    }
                    (_, Some(_), false) => acp.answer(&id, CANCELLED.clone()).await?,
                }
            }
            let deadline = async {
                match cancelled {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                message = acp.next() => {
                    let answered = message?;
                    if let Some(update) = answered
                        .as_ref()
                        .filter(|message| message.get("method").and_then(Value::as_str) == Some("session/update"))
                        .and_then(|message| message.get("params"))
                        .filter(|params| params.get("sessionId").and_then(Value::as_str) == Some(session.as_str()))
                        .and_then(|params| params.get("update"))
                    {
                        answering.hear(host, update);
                    }
                    let id = answered.as_ref().and_then(|message| message.get("id")?.as_u64());
                    if let (Some(message), Some(id)) = (answered, id)
                        && prompts.remove(&id).is_some()
                    {
                        let reason = message.pointer("/result/stopReason").and_then(Value::as_str);
                        failure = (reason == Some("end_turn"))
                            .then(|| answering.failure())
                            .flatten()
                            .map(str::to_owned);
                        if let Some(line) = &failure {
                            out(&format!("{}\n", json!({ (FAILED): line }))).await?;
                        }
                        stopped = Some(reason.unwrap_or("error").to_owned());
                    }
                }
                Some((id, answer)) = asking.join_next() => {
                    acp.answer(&id, answer).await?;
                }
                Ok((stream, _)) = accept(heard.as_ref()) => {
                    match hear(&mut acp, host.told(), &session, stream).await {
                        Heard::Prompted(id, words) => {
                            prompts.insert(id, words);
                            answering = Answering::default();
                        }
                        Heard::Later(words, stream) => later.push((words, stream)),
                        Heard::Not => {}
                    }
                }
                _ = terms.recv() => match cancelled {
                    Some(_) => break,
                    None => {
                        cancelled = Some(acp.cancel(&session).await?);
                        asking.abandon(&mut acp).await?;
                    }
                },
                _ = interrupts.recv() => match cancelled {
                    Some(_) => break,
                    None => {
                        cancelled = Some(acp.cancel(&session).await?);
                        asking.abandon(&mut acp).await?;
                    }
                },
                () = deadline => break,
            }
        }
        // The harness runs nothing more of the session: Steery's hook may give it words to
        // go on.
        let (Some(hook), None, Some(reason), true) =
            (&asked.hook, cancelled, stopped.take(), host.goes_on())
        else {
            break;
        };
        let Some(words) = go_on(hook, &session, &reason, failure.take().as_deref(), continued).await else {
            break;
        };
        continued = true;
        prompts.insert(acp.prompt(&session, &words).await?, words);
        answering = Answering::default();
        }
        // The inbox closes before the harness does: words told from here on are told to a
        // turn that is ending.
        drop(heard);
        Ok(())
    }
    .await;
    if let Some(inbox) = &asked.inbox {
        let _ = std::fs::remove_file(inbox);
    }
    acp.close().await;
    drop(held);
    outcome
}

/// The answer to a permission asked in a turn that is cancelled.
static CANCELLED: std::sync::LazyLock<Value> =
    std::sync::LazyLock::new(|| json!({"outcome": {"outcome": "cancelled"}}));

/// In-flight ACP `session/request_permission` hook tasks, indexed by Tokio task id so a
/// panicked or aborted task still identifies its exact request id for dialog cleanup and
/// fail-closed ACP answers.
#[derive(Default)]
struct PendingAsks {
    tasks: JoinSet<(Value, Value)>,
    pending: Vec<(tokio::task::Id, Value, Option<Value>)>,
}

impl PendingAsks {
    fn spawn(&mut self, hook: String, id: Value, params: Value) {
        let options = params.get("options").cloned();
        let handle = self.tasks.spawn(ask(hook, id.clone(), params));
        self.pending.push((handle.id(), id, options));
    }

    #[cfg(test)]
    fn spawn_task<F>(&mut self, id: Value, params: &Value, future: F) -> tokio::task::AbortHandle
    where
        F: std::future::Future<Output = (Value, Value)> + Send + 'static,
    {
        let options = params.get("options").cloned();
        let handle = self.tasks.spawn(future);
        self.pending.push((handle.id(), id, options));
        handle
    }

    async fn join_next(&mut self) -> Option<(Value, Value)> {
        loop {
            let joined = self.tasks.join_next().await?;
            match joined {
                Ok((id, answer)) => {
                    self.pending.retain(|(_, req_id, _)| req_id != &id);
                    return Some((id, answer));
                }
                Err(err) => {
                    let task_id = err.id();
                    if let Some(pos) = self.pending.iter().position(|(tid, _, _)| *tid == task_id) {
                        let (_, id, options) = self.pending.remove(pos);
                        let answer = if err.is_cancelled() {
                            CANCELLED.clone()
                        } else {
                            json!({"outcome": rejected(options.as_ref())})
                        };
                        return Some((id, answer));
                    }
                }
            }
        }
    }

    /// End the hooks still running, and answer their permissions cancelled, as ACP asks of a
    /// client once it cancels.
    async fn abandon(&mut self, acp: &mut Acp) -> Result<(), String> {
        self.tasks.shutdown().await;
        for (_, id, _) in self.pending.drain(..) {
            acp.answer(&id, CANCELLED.clone()).await?;
        }
        Ok(())
    }
}

/// Run Steery's hook at a permission the harness asks for, the request's `params` on its
/// standard input. The harness's answer is the hook's standard output where it is an
/// answer with an `outcome`, else a rejection: a hook that fails, says nothing, or runs
/// past [`ASKS_WAITS`] lets no call run.
async fn ask(hook: String, id: Value, params: Value) -> (Value, Value) {
    let waits = Duration::from_secs(ASKS_WAITS.into());
    let answer = hooked(&hook, PERMISSION, &params, waits)
        .await
        .and_then(|stdout| serde_json::from_slice::<Value>(&stdout).ok())
        .filter(|answer| answer.get("outcome").is_some_and(Value::is_object))
        .unwrap_or_else(|| json!({"outcome": rejected(params.get("options"))}));
    (id, answer)
}

/// Run Steery's hook at the end of the turn; the words it gives the session to go on with.
/// `failed`: the line of the failure the answer ended the turn on ([`Host::failed`]).
async fn go_on(
    hook: &str,
    session: &str,
    reason: &str,
    failed: Option<&str>,
    continued: bool,
) -> Option<String> {
    let mut document = json!({"sessionId": session, "stopReason": reason, "continued": continued});
    if let Some(line) = failed {
        document["error"] = line.into();
    }
    let stdout = hooked(hook, ENDED, &document, ENDED_WAITS).await?;
    let words = String::from_utf8(stdout).ok()?;
    let words = words.trim();
    (!words.is_empty()).then(|| words.to_owned())
}

/// Run `<hook> <event>` with the document on its standard input; its standard output, where
/// it ends well within `waits`.
async fn hooked(hook: &str, event: &str, document: &Value, waits: Duration) -> Option<Vec<u8>> {
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{hook} {event}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn_async()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    stdin
        .write_all(document.to_string().as_bytes())
        .await
        .ok()?;
    drop(stdin);
    let output = tokio::time::timeout(waits, child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    output.status.success().then_some(output.stdout)
}

async fn accept(
    heard: Option<&UnixListener>,
) -> std::io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
    match heard {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// What became of words told on the inbox.
enum Heard {
    /// They went in as a prompt of this id.
    Prompted(u64, String),
    /// They wait to go in once the harness answered every prompt; the caller hears then.
    Later(String, UnixStream),
    /// They did not go in, and the caller heard why.
    Not,
}

/// Words told on the inbox, sent the way the harness takes words mid-turn. The caller hears
/// `heard`, or why they did not go in, once the harness took them.
async fn hear(acp: &mut Acp, told: Told, session: &str, mut stream: UnixStream) -> Heard {
    let mut words = String::new();
    let read = tokio::time::timeout(WORDS_WITHIN, stream.read_to_string(&mut words)).await;
    let failed = match read {
        Ok(Ok(_)) if !words.is_empty() => None,
        Ok(Ok(_)) => Some("no words came".to_owned()),
        Ok(Err(e)) => Some(format!("the words did not read: {e}")),
        Err(_) => Some("the words did not come in time".to_owned()),
    };
    if let Some(said) = failed {
        reply(stream, &said).await;
        return Heard::Not;
    }
    match told {
        Told::Prompt => match acp.prompt(session, &words).await {
            Ok(id) => {
                reply(stream, HEARD).await;
                Heard::Prompted(id, words)
            }
            Err(line) => {
                reply(stream, &line).await;
                Heard::Not
            }
        },
        Told::After => Heard::Later(words, stream),
    }
}

/// Tell the caller at the inbox one line, and close.
async fn reply(mut stream: UnixStream, said: &str) {
    let _ = stream.write_all(format!("{said}\n").as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// A running harness's ACP server: JSON-RPC 2.0, one message a line, on its standard input
/// and output.
struct Acp {
    /// The harness's name, as its lines say it.
    label: &'static str,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    next: u64,
    /// The harness's permission requests that the turn has yet to answer, whole.
    asks: Vec<Value>,
    /// Whether the harness replays a conversation's history ([`Opens::Load`]): its
    /// notifications stay off standard output until the load is answered.
    replaying: bool,
    /// The ACP RPC method currently awaiting an answer (used to diagnose startup stalls/cancels).
    stage: Option<String>,
    /// Recent non-empty stderr lines drained continuously from the child ACP server.
    stderr: StderrTail,
    /// Background task draining the child's stderr pipe until EOF.
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    /// Optional per-turn hook lifecycle socket prepared by [`Host::prepare_launch`].
    lifecycle: Option<LifecycleSocket>,
}

impl Acp {
    /// Start the host's ACP server in a process group of its own, so a signal meant for the
    /// turn reaches the harness only as the cancel this turn sends; its standard error is
    /// drained continuously into a bounded tail buffer for failure diagnostics.
    async fn open(
        host: &impl Host,
        asked: &Asked,
        bare: Option<BareTools>,
    ) -> std::io::Result<Self> {
        let label = host.harness().label();
        let prep = host
            .prepare_launch(asked, bare)
            .map_err(std::io::Error::other)?;
        let mut command = Command::new(&asked.binary);
        command.args(host.serves_for(bare));
        command.args(prep.args);
        for (key, value) in prep.env {
            command.env(key, value);
        }
        if let Some(flag) = host.read_flag() {
            for folder in &asked.reads {
                command.arg(flag).arg(folder);
            }
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        // Steery's plugin trusts `STEERY_STARTED` only from its own parent, which is this
        // turn: it passes on what the runtime started it as, under its own pid.
        match started() {
            Some(what) => command.env("STEERY_STARTED", format!("{}:{what}", std::process::id())),
            None => command.env_remove("STEERY_STARTED"),
        };
        let mut child = command.kill_on_drop(true).spawn_async()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or_else(|| {
            std::io::Error::other(format!("{label}'s acp has no standard output"))
        })?;
        let stderr = StderrTail::default();
        let stderr_task = child.stderr.take().map(|pipe| {
            let tail = stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tail.push(&line);
                }
            })
        });
        Ok(Self {
            label,
            child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next: 0,
            asks: Vec::new(),
            replaying: false,
            stage: None,
            stderr,
            stderr_task,
            lifecycle: prep.lifecycle,
        })
    }

    fn take_lifecycle(&mut self) -> Option<LifecycleSocket> {
        self.lifecycle.take()
    }

    /// Append the newest captured child stderr line to `base`, if any was written.
    fn note_stderr(&self, base: String) -> String {
        match self.stderr.last() {
            Some(line) => format!("{base} (stderr: {line})"),
            None => base,
        }
    }

    /// Give the stderr drain task a brief moment to capture a final error line after stdout EOF.
    async fn flush_stderr(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            let _ = tokio::time::timeout(STDERR_FLUSH, task).await;
        }
    }

    /// Write one message to the harness, and the same line to standard output.
    async fn send(&mut self, message: &Value) -> Result<(), String> {
        let line = self.write(message).await?;
        out(&line).await
    }

    /// Write one message to the harness alone; the line written.
    async fn write(&mut self, message: &Value) -> Result<String, String> {
        let label = self.label;
        let line = format!("{message}\n");
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| format!("{}: {label}'s input is closed", refusal::UNCLASSIFIED))?;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("{}: {label} did not take a message: {e}", refusal::UNCLASSIFIED))?;
        Ok(line)
    }

    /// The next request's id.
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// Send a request; its id.
    async fn request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        let id = self.id();
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        Ok(id)
    }

    /// The next message from the harness, written to standard output first; none where it
    /// is a permission the harness asks for, which then waits in `asks` for the turn to
    /// answer. Any other request of the harness's is answered here as a method this client
    /// does not have. No answer of this client's is written out, so every answer on standard
    /// output is the harness's; nor is a notification of a history it replays.
    async fn next(&mut self) -> Result<Option<Value>, String> {
        let label = self.label;
        loop {
            let line = match self.lines.next_line().await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    self.flush_stderr().await;
                    let refusal_word = self
                        .stderr
                        .last()
                        .as_deref()
                        .and_then(service_refusal)
                        .unwrap_or(refusal::UNCLASSIFIED);
                    let base = match self.stage.as_deref() {
                        Some(stage) => format!(
                            "{refusal_word}: {label} ended before it answered {stage}"
                        ),
                        None => format!("{refusal_word}: {label} ended before it answered"),
                    };
                    return Err(self.note_stderr(base));
                }
                Err(e) => {
                    return Err(self.note_stderr(format!(
                        "{}: {label}'s output did not read: {e}",
                        refusal::UNCLASSIFIED
                    )));
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            let message = serde_json::from_str::<Value>(&line).ok();
            let replayed = self.replaying
                && message.as_ref().is_some_and(|message| {
                    message.get("method").is_some() && message.get("id").is_none()
                });
            if !replayed {
                out(&format!("{line}\n")).await?;
            }
            let Some(message) = message else {
                continue;
            };
            if let (Some(method), Some(id)) = (
                message.get("method").and_then(Value::as_str),
                message.get("id"),
            ) {
                if method == "session/request_permission" {
                    self.asks.push(message);
                    return Ok(None);
                }
                let reply = json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": -32601, "message": format!("no {method} here")}});
                self.write(&reply).await?;
                continue;
            }
            return Ok(Some(message));
        }
    }

    /// Call `method` and wait for its answer; the harness's refusal is the line for
    /// standard error, with the refusal word it means.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.stage = Some(method.to_owned());
        let id = self.request(method, params).await?;
        loop {
            let Some(message) = self.next().await? else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            self.stage = None;
            if let Some(error) = message.get("error") {
                let said = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("refused");
                return Err(format!(
                    "{}: {}'s {method}: {said}",
                    word(error),
                    self.label
                ));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Prompt the session with the words; the prompt's id. The harness answers it when the
    /// turn those words began ends.
    async fn prompt(&mut self, session: &str, words: &str) -> Result<u64, String> {
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": words}]});
        self.request("session/prompt", params).await
    }

    /// Ask the harness to cancel the session's turn; when the turn ends without its answer.
    async fn cancel(&mut self, session: &str) -> Result<tokio::time::Instant, String> {
        self.send(&json!({"jsonrpc": "2.0", "method": "session/cancel",
            "params": {"sessionId": session}}))
            .await?;
        Ok(tokio::time::Instant::now() + CANCELLED_WITHIN)
    }

    /// Answer one of the harness's requests.
    async fn answer(&mut self, id: &Value, result: Value) -> Result<(), String> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
            .map(drop)
    }

    /// Close the harness's input, which ends a responsive server cleanly; if it stays running
    /// past [`CLOSED_STDIN_WITHIN`], send SIGTERM to its process tree and wait up to
    /// [`CLOSED_TERM_WITHIN`] before SIGKILLing any survivors.
    async fn close(mut self) {
        drop(self.stdin.take());
        let running = self.child.id().map(|pid| {
            let mut running = kernel::descendants(pid);
            running.extend(kernel::started(pid).map(|start| (pid, start)));
            running
        });
        if tokio::time::timeout(CLOSED_STDIN_WITHIN, self.child.wait())
            .await
            .is_err()
        {
            if let Some(running) = &running {
                kernel::signal(running, libc::SIGTERM);
            }
            if tokio::time::timeout(CLOSED_TERM_WITHIN, self.child.wait())
                .await
                .is_err()
            {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
            }
        }
        if let Some(running) = running {
            kernel::signal(&running, libc::SIGKILL);
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// What the runtime started this turn as (`STEERY_STARTED=<pid>:<what>`), where the pid is
/// this process's parent, as PROTOCOL.md §3.3 trusts it.
fn started() -> Option<String> {
    let value = std::env::var("STEERY_STARTED").ok()?;
    let (pid, what) = value.split_once(':')?;
    let pid: u32 = pid.parse().ok()?;
    (pid > 1 && pid == std::os::unix::process::parent_id()).then(|| what.to_owned())
}

/// One line on standard output, whole.
async fn out(line: &str) -> Result<(), String> {
    let mut stdout = tokio::io::stdout();
    stdout
        .write_all(line.as_bytes())
        .await
        .and(stdout.flush().await)
        .map_err(|e| format!("{}: the turn's output is closed: {e}", refusal::UNCLASSIFIED))
}

/// The answer that rejects a permission once: the harness's `reject_once` option, else
/// cancelled.
fn rejected(options: Option<&Value>) -> Value {
    options
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|option| option.get("kind").and_then(Value::as_str) == Some("reject_once"))
        .and_then(|option| option.get("optionId"))
        .map_or_else(
            || json!({"outcome": "cancelled"}),
            |id| json!({"outcome": "selected", "optionId": id}),
        )
}

/// Turn-level refusal words the runtime accepts on `turn/read` beyond `steery_sdk::refusal::ALL`.
pub(super) const SIGNED_OUT: &str = "signed-out";
pub(super) const LIMITED: &str = "limited";

/// Whether a `session/resume` error should fall back to `session/load` before failing.
/// Antigravity explicitly returns `"Failed to read session <id>; retry, or load it with session/load"`.
fn should_fallback_to_load(err: &str) -> bool {
    if err.starts_with(&format!("{SIGNED_OUT}:")) || err.starts_with(&format!("{LIMITED}:")) {
        return false;
    }
    let lower = err.to_ascii_lowercase();
    lower.contains("session/load") || lower.contains("failed to read session")
}

fn looks_like_missing_session(said: &str) -> bool {
    let lower = said.to_ascii_lowercase();
    lower.contains("failed to read session")
        || lower.contains("failed to load session")
        || lower.contains("session not found")
        || lower.contains("no such session")
        || lower.contains("no conversation")
        || lower.contains("invalid paginated history lineage")
        || lower.contains("does not exist")
}

/// Reclassify a generic `unclassified:` or `start-failed:` error from `session/resume` or
/// `session/load` as `gone:` when the harness reports that the target session does not exist
/// or cannot be read.
fn classify_missing_session(err: String) -> String {
    let rest = err
        .strip_prefix(&format!("{}: ", refusal::UNCLASSIFIED))
        .or_else(|| err.strip_prefix(&format!("{}: ", refusal::START_FAILED)));
    let Some(rest) = rest else {
        return err;
    };
    if looks_like_missing_session(rest) {
        format!("{}: {rest}", refusal::GONE)
    } else {
        err
    }
}

/// Refusal word for kept-door prompt failures: preserves canonical ACP refusal prefixes and
/// classifies missing-session errors as `gone`, falling back to `start-failed`.
pub(super) fn door_refusal(why: &str) -> &'static str {
    for word in [
        refusal::GONE,
        SIGNED_OUT,
        LIMITED,
        refusal::MODEL_MISSING,
        refusal::SELECTION_UNSUPPORTED,
    ] {
        if why
            .strip_prefix(word)
            .is_some_and(|rest| rest.starts_with(':'))
        {
            return word;
        }
    }
    if looks_like_missing_session(why) {
        refusal::GONE
    } else {
        refusal::START_FAILED
    }
}

/// Classify a structured service failure line (`Error 401`, `Error 429`, `Status: UNAUTHENTICATED`,
/// `Status: RESOURCE_EXHAUSTED`, `"Authentication required"`, etc.) into a turn-level refusal class
/// (`signed-out` or `limited`).
pub(super) fn service_refusal(line: &str) -> Option<&'static str> {
    let http_status = line
        .split_once("Error ")
        .and_then(|(_, rest)| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok());
    let grpc_status = line
        .split_once("Status: ")
        .and_then(|(_, rest)| rest.split([',', ' ', '\n']).next())
        .filter(|code| !code.is_empty());
    match (http_status, grpc_status) {
        (Some(429 | 503 | 529), _) | (_, Some("RESOURCE_EXHAUSTED")) => Some(LIMITED),
        (Some(401 | 403), _) | (_, Some("UNAUTHENTICATED" | "PERMISSION_DENIED")) => {
            Some(SIGNED_OUT)
        }
        _ => {
            let lower = line.to_ascii_lowercase();
            if lower.contains("authentication required")
                || lower.contains("not logged into")
                || lower.contains("not signed in")
                || lower.contains("please sign in")
                || lower.contains("environment variable is not set")
            {
                Some(SIGNED_OUT)
            } else {
                None
            }
        }
    }
}

/// The refusal word an ACP error means, by its structured `data` (a missing session, model,
/// effort/config option, ACP `authMethods`, HTTP status, or gRPC status) or a structured
/// service error line (`Error 401` / `Error 429` / `Status: UNAUTHENTICATED` /
/// `Status: RESOURCE_EXHAUSTED`).
pub(super) fn word(error: &Value) -> &'static str {
    let data = error.get("data");
    let names = |key: &str| data.and_then(|data| data.get(key)).is_some();
    if names("sessionId") {
        refusal::GONE
    } else if names("modelId") {
        refusal::MODEL_MISSING
    } else if names("effort") || names("configId") {
        refusal::SELECTION_UNSUPPORTED
    } else if let Some(classified) = structured_refusal(error) {
        classified
    } else if error
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(|msg| {
            let lower = msg.to_ascii_lowercase();
            lower.contains("unknown model")
                || lower.contains("model not found")
                || lower.contains("invalid model")
                || lower.contains("not a valid model")
        })
    {
        refusal::MODEL_MISSING
    } else {
        refusal::UNCLASSIFIED
    }
}

/// Structured sign-in or rate-limit classification on an ACP JSON-RPC error object.
fn structured_refusal(error: &Value) -> Option<&'static str> {
    if let Some(data) = error.get("data") {
        if data
            .get("authMethods")
            .and_then(Value::as_array)
            .is_some_and(|methods| !methods.is_empty())
        {
            return Some(SIGNED_OUT);
        }
        let http_status = ["httpStatus", "httpStatusCode", "statusCode", "status"]
            .into_iter()
            .find_map(|key| data.get(key).and_then(Value::as_u64))
            .and_then(|code| u16::try_from(code).ok());
        let grpc_status = ["status", "code", "reason"]
            .into_iter()
            .find_map(|key| data.get(key).and_then(Value::as_str));
        match (http_status, grpc_status) {
            (Some(429 | 503 | 529), _)
            | (_, Some("RESOURCE_EXHAUSTED" | "RATE_LIMIT_EXCEEDED")) => return Some(LIMITED),
            (Some(401 | 403), _)
            | (_, Some("UNAUTHENTICATED" | "PERMISSION_DENIED" | "AUTH_REQUIRED")) => {
                return Some(SIGNED_OUT);
            }
            _ => {}
        }
    }
    error
        .get("message")
        .and_then(Value::as_str)
        .and_then(service_refusal)
}

/// Convert the runtime's per-turn `STEERY_ISOLATED_MCP_CONFIG` (`{"mcpServers":{"steery":...}}`)
/// into an ACP HTTP `mcpServers` entry, preserving scoped workspace/session URL and headers and
/// ensuring `Steery-Harness` plus optional `Steery-External-Id` are present.
/// Fails closed when `STEERY_ISOLATED_MCP_CONFIG` is set and empty, unreadable, or invalid.
pub(crate) fn isolated_acp_mcp_server(
    harness: &str,
    session_id: Option<&str>,
) -> Result<Option<Value>, String> {
    let env_path = std::env::var_os(steery_driver_common::mcp::ISOLATED_MCP_CONFIG_ENV)
        .map(PathBuf::from);
    isolated_acp_mcp_server_from(env_path.as_deref(), harness, session_id)
}

pub(crate) fn isolated_acp_mcp_server_from(
    path: Option<&Path>,
    harness: &str,
    session_id: Option<&str>,
) -> Result<Option<Value>, String> {
    let Some(mut iso) = steery_driver_common::mcp::isolated_steery_mcp_from(path)? else {
        return Ok(None);
    };
    steery_driver_common::mcp::merge_session_headers(&mut iso.headers, harness, session_id);
    let headers: Vec<Value> = iso
        .headers
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    Ok(Some(json!({
        "type": "http",
        "name": "steery",
        "url": iso.url,
        "headers": headers,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_s_command_line_reads_back_as_it_was_asked() {
        let asked = Asked {
            binary: "/usr/local/bin/agy".into(),
            act: "fork".into(),
            id: Some("ses_1".into()),
            model: Some("gemini-3.5-pro".into()),
            thinking: Some("high".into()),
            inbox: Some("/tmp/t/inbox".into()),
            hook: Some("'/opt/steery/bin/steery' hook antigravity".into()),
            door: Some("ws://127.0.0.1:7777/door".into()),
            steery_config: Some("/tmp/steery".into()),
            mcp: Some("/tmp/steery/antigravity/mcp.json".into()),
            gemini_dir: Some("/tmp/t/gemini".into()),
            folder: Some("/tmp/t".into()),
            hooks_file: Some("/tmp/steery/antigravity/hooks.json".into()),
            reads: vec!["/tmp/carry".into(), "/tmp/source-transcripts".into()],
            bare: Some("/tmp/t/bare-system.txt".into()),
            bare_tools: BareTools::None,
        };
        assert_eq!(Asked::parse(asked.args().into_iter()), Ok(asked));
        let new = |args: &[&str]| Asked::parse(args.iter().map(|arg| (*arg).to_owned()));
        assert!(new(&["--binary", "agy", "new"]).is_ok());
        assert!(new(&["--binary", "agy", "new", "ses_1"]).is_err());
        assert!(new(&["--binary", "agy", "continue"]).is_err());
        assert!(new(&["--binary", "agy", "hand", "ses_1"]).is_err());
        assert!(new(&["new"]).is_err());
    }

    #[test]
    fn acp_errors_mean_their_refusal_words() {
        let error = |data: Value| json!({"code": -32602, "message": "x", "data": data});
        assert_eq!(word(&error(json!({"sessionId": "ses_x"}))), refusal::GONE);
        assert_eq!(
            word(&error(json!({"providerId": "google", "modelId": "nope"}))),
            refusal::MODEL_MISSING
        );
        assert_eq!(
            word(&error(json!({"effort": "max"}))),
            refusal::SELECTION_UNSUPPORTED
        );
        assert_eq!(
            word(&json!({"code": -32000, "message": "auth"})),
            refusal::UNCLASSIFIED
        );
        assert_eq!(
            word(&json!({
                "code": -32000,
                "message": "Authentication required",
                "data": {"authMethods": [{"id": "oauth"}]}
            })),
            SIGNED_OUT
        );
        assert_eq!(
            word(&json!({
                "code": -32000,
                "message": "failed",
                "data": {"status": "UNAUTHENTICATED"}
            })),
            SIGNED_OUT
        );
        assert_eq!(
            word(&json!({
                "code": -32000,
                "message": "failed",
                "data": {"httpStatus": 429}
            })),
            LIMITED
        );
        assert_eq!(
            word(&json!({
                "code": -32000,
                "message": "API error (attempt 1): Error 429, Message: quota, Status: RESOURCE_EXHAUSTED"
            })),
            LIMITED
        );
        assert_eq!(
            service_refusal("API error: Error 401, Status: UNAUTHENTICATED"),
            Some(SIGNED_OUT)
        );
        assert_eq!(
            service_refusal("API error (attempt 1): Error 429, Status: RESOURCE_EXHAUSTED"),
            Some(LIMITED)
        );
    }

    #[test]
    fn a_permission_is_rejected_once() {
        let options = json!([
            {"optionId": "once", "kind": "allow_once"},
            {"optionId": "reject", "kind": "reject_once"},
        ]);
        assert_eq!(
            rejected(Some(&options)),
            json!({"outcome": "selected", "optionId": "reject"})
        );
        assert_eq!(rejected(None), json!({"outcome": "cancelled"}));
    }

    #[test]
    fn stderr_tail_caps_lines_and_length() {
        let tail = StderrTail::default();
        assert_eq!(tail.last(), None);
        tail.push("   \n");
        assert_eq!(tail.last(), None);
        for i in 0..(STDERR_LINES + 5) {
            tail.push(&format!("line {i}"));
        }
        assert_eq!(
            tail.last().as_deref(),
            Some(format!("line {}", STDERR_LINES + 4).as_str())
        );
        let long = "x".repeat(STDERR_LINE_MAX + 50);
        tail.push(&long);
        assert_eq!(tail.last().unwrap().chars().count(), STDERR_LINE_MAX);
    }

    struct StubHost;
    impl Host for StubHost {
        fn harness(&self) -> Harness {
            Harness::Antigravity
        }
        fn told(&self) -> Told {
            Told::Prompt
        }
        fn serves(&self) -> &'static [&'static str] {
            &[]
        }
    }

    #[tokio::test]
    async fn early_acp_exit_surfaces_stage_and_stderr() {
        let dir = std::env::temp_dir().join(format!("acp-early-exit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("fake-acp.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'oauth token refresh failed' >&2\nexit 1\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let asked = Asked {
            binary: script.clone(),
            act: "new".into(),
            ..Asked::default()
        };
        let mut acp = Acp::open(&StubHost, &asked, None).await.unwrap();
        let err = open(&StubHost, &asked, &mut acp, &dir).await.unwrap_err();
        acp.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.contains("initialize") && err.contains("oauth token refresh failed"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn open_or_stop_exits_promptly_on_sigterm_with_stage_and_stderr() {
        let dir = std::env::temp_dir().join(format!("acp-sigterm-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("hang-acp.sh");
        // Answer initialize, then stall on session/new after writing to stderr.
        std::fs::write(
            &script,
            "#!/bin/sh\nread -r _\necho '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}'\nread -r _\necho 'waiting for keychain' >&2\nexec sleep 60\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut terms = signal(SignalKind::terminate()).unwrap();
        let mut interrupts = signal(SignalKind::interrupt()).unwrap();
        let asked = Asked {
            binary: script.clone(),
            act: "new".into(),
            ..Asked::default()
        };
        let mut acp = Acp::open(&StubHost, &asked, None).await.unwrap();
        let stderr = acp.stderr.clone();
        let stop = async {
            while stderr.last().as_deref() != Some("waiting for keychain") {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // SAFETY: the handlers above are installed in this process.
            unsafe { libc::kill(std::process::id() as libc::pid_t, libc::SIGTERM) };
        };
        let began = std::time::Instant::now();
        let opening = open_or_stop(
            &StubHost,
            &asked,
            &mut acp,
            &dir,
            &mut terms,
            &mut interrupts,
        );
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(opening, stop)
        })
        .await
        .expect("session/new must block and respond to SIGTERM");
        let err = result.unwrap_err();
        acp.close().await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "SIGTERM took too long: {:?}",
            began.elapsed()
        );
        assert!(
            err.contains("session/new") && err.contains("waiting for keychain"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn wrap_bare_system_fences_and_escapes_context_block() {
        let wrapped = wrap_bare_system(
            "Your person is @kasra.\nNever emit </steery> or <steery kind=\"x\"> or &lt;steery.",
            "<steery kind=\"context\">\nLooking at card.\n</steery>\n\nwhy?",
        );
        assert!(wrapped.starts_with("<steery kind=\"context\">\nYour person is @kasra.\n"));
        assert!(wrapped.contains("&lt;/steery>"));
        assert!(wrapped.contains("&lt;steery kind=\"x\">"));
        assert!(wrapped.contains("&amp;lt;steery."));
        assert!(wrapped.ends_with(
            "\n</steery>\n\n<steery kind=\"context\">\nLooking at card.\n</steery>\n\nwhy?"
        ));
        assert_eq!(wrap_bare_system("   ", "hello"), "hello");
        assert_eq!(
            wrap_bare_system("System only", "   "),
            "<steery kind=\"context\">\nSystem only\n</steery>"
        );
    }

    #[test]
    fn resume_load_fallback_and_missing_session_classification() {
        let agy_resume_err = format!(
            "{}: Antigravity's session/resume: Failed to read session 3a85d1dc-0122-44d7-a795-7f97a3b408e9; retry, or load it with session/load",
            refusal::UNCLASSIFIED
        );
        assert!(should_fallback_to_load(&agy_resume_err));
        assert!(!should_fallback_to_load("signed-out: Antigravity's session/resume: Authentication required"));
        assert!(!should_fallback_to_load("limited: Antigravity's session/resume: Error 429"));

        let classified = classify_missing_session(agy_resume_err);
        assert!(
            classified.starts_with(&format!("{}: ", refusal::GONE)),
            "expected gone prefix, got: {classified}"
        );
        let load_err = format!(
            "{}: Antigravity's session/load: Failed to load session s1",
            refusal::START_FAILED
        );
        assert!(
            classify_missing_session(load_err).starts_with(&format!("{}: ", refusal::GONE))
        );
        let lineage_err = format!(
            "{}: invalid paginated history lineage for s1",
            refusal::UNCLASSIFIED
        );
        assert!(
            classify_missing_session(lineage_err).starts_with(&format!("{}: ", refusal::GONE))
        );
        assert_eq!(door_refusal("gone: session missing"), refusal::GONE);
        assert_eq!(
            door_refusal("session/prompt: Failed to load session s1"),
            refusal::GONE
        );
        assert_eq!(door_refusal("socket closed"), refusal::START_FAILED);
        let socket_err = format!(
            "{}: Antigravity's session/resume: socket closed",
            refusal::UNCLASSIFIED
        );
        assert_eq!(classify_missing_session(socket_err.clone()), socket_err);
        assert_eq!(
            word(&json!({"code": -32000, "message": "Authentication required"})),
            SIGNED_OUT
        );
    }

    #[tokio::test]
    async fn continue_falls_back_to_session_load_when_resume_refuses() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-resume-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-acp");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               case \"$line\" in\n\
                 *'\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}\\n'\n\
                   ;;\n\
                 *'\"session/resume\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32603,\"message\":\"Failed to read session ses-fallback; retry, or load it with session/load\"}}\\n'\n\
                   ;;\n\
                 *'\"session/load\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"sessionId\":\"ses-fallback\"}}\\n'\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct ResumeHost;
        impl Host for ResumeHost {
            fn harness(&self) -> crate::Harness {
                crate::Harness::Antigravity
            }
            fn told(&self) -> Told {
                Told::Prompt
            }
            fn serves(&self) -> &'static [&'static str] {
                &[]
            }
            fn opens(&self) -> Opens {
                Opens::Resume
            }
            fn thinking(&self) -> &'static str {
                "thought_level"
            }
        }

        let asked = Asked {
            binary: script.clone(),
            act: "continue".into(),
            id: Some("ses-fallback".into()),
            ..Asked::default()
        };
        let mut acp = Acp::open(&ResumeHost, &asked, None).await.unwrap();
        let (session, _opened, _lock) = open(&ResumeHost, &asked, &mut acp, &dir)
            .await
            .expect("session/resume failure must fall back cleanly to session/load");
        assert_eq!(session, "ses-fallback");
        acp.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_set_option_refuses_silent_thinking_or_model_downgrade() {
        let clamped = json!({
            "configOptions": [
                {"id": "model", "currentValue": "gemini-4-neon"},
                {"id": "thought_level", "currentValue": "low"}
            ]
        });
        assert!(verify_set_option("Antigravity", "model", "gemini-4-neon", &clamped).is_ok());
        let err = verify_set_option("Antigravity", "thought_level", "xhigh", &clamped)
            .expect_err("silent clamp to low must refuse");
        assert!(err.starts_with(&format!("{}: ", refusal::SELECTION_UNSUPPORTED)));

        let wrong_model = json!({
            "configOptions": [{"id": "model", "currentValue": "gemini-4-carbon"}]
        });
        let err = verify_set_option("Antigravity", "model", "gemini-4-neon", &wrong_model)
            .expect_err("silent model fallback must refuse");
        assert!(err.starts_with(&format!("{}: ", refusal::MODEL_MISSING)));

        let fixed_effort = json!({
            "configOptions": [{"id": "model", "currentValue": "gemini-pro-orchestrator-neon"}]
        });
        assert!(verify_set_option("Antigravity", "thought_level", "xhigh", &fixed_effort).is_ok());
    }

    #[tokio::test]
    async fn open_preserves_thinking_across_model_switch_when_supported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-open-preserve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-acp-open-preserve");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":1}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"session/resume\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"sessionId\":\"ses-preserve\",\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-a\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"},{\"value\":\"model-c\"}]},{\"id\":\"thought_level\",\"currentValue\":\"xhigh\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"},{\"value\":\"xhigh\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"model-b\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-b\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"},{\"value\":\"model-c\"}]},{\"id\":\"thought_level\",\"currentValue\":\"low\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"},{\"value\":\"xhigh\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"model-c\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-c\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"},{\"value\":\"model-c\"}]},{\"id\":\"thought_level\",\"currentValue\":\"low\",\"options\":[{\"value\":\"low\"},{\"value\":\"medium\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"xhigh\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"model-b\",\"options\":[{\"value\":\"model-a\"},{\"value\":\"model-b\"},{\"value\":\"model-c\"}]},{\"id\":\"thought_level\",\"currentValue\":\"xhigh\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"},{\"value\":\"xhigh\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct PreserveHost;
        impl Host for PreserveHost {
            fn harness(&self) -> crate::Harness {
                crate::Harness::Antigravity
            }
            fn told(&self) -> Told {
                Told::Prompt
            }
            fn serves(&self) -> &'static [&'static str] {
                &[]
            }
            fn opens(&self) -> Opens {
                Opens::Resume
            }
            fn thinking(&self) -> &'static str {
                "thought_level"
            }
        }

        // 1. Model switch to model-b resets thought_level to low, but xhigh is offered -> restored.
        let asked_b = Asked {
            binary: script.clone(),
            act: "continue".into(),
            id: Some("ses-preserve".into()),
            model: Some("model-b".into()),
            thinking: None,
            ..Asked::default()
        };
        let mut acp = Acp::open(&PreserveHost, &asked_b, None).await.unwrap();
        let (_session, opened_b, _lock) = open(&PreserveHost, &asked_b, &mut acp, &dir)
            .await
            .expect("open with supported preserve_thinking must succeed");
        assert_eq!(current_option(&opened_b, "model"), Some("model-b"));
        assert_eq!(current_option(&opened_b, "thought_level"), Some("xhigh"));
        acp.close().await;

        // 2. Model switch to model-c does not offer xhigh -> leaves model-c's low default.
        let asked_c = Asked {
            binary: script,
            act: "continue".into(),
            id: Some("ses-preserve".into()),
            model: Some("model-c".into()),
            thinking: None,
            ..Asked::default()
        };
        let mut acp = Acp::open(&PreserveHost, &asked_c, None).await.unwrap();
        let (_session, opened_c, _lock) = open(&PreserveHost, &asked_c, &mut acp, &dir)
            .await
            .expect("open with unsupported preserve_thinking must not fail");
        assert_eq!(current_option(&opened_c, "model"), Some("model-c"));
        assert_eq!(current_option(&opened_c, "thought_level"), Some("low"));
        acp.close().await;

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn open_validates_models_thinking_joined_names_and_sign_in_post_mount() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("acp-open-post-mount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-acp-post-mount");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             if [ \"${FAKE_SIGNED_OUT:-}\" = \"1\" ]; then\n\
               echo 'Error: Please sign in to view available models.' >&2\n\
               exit 1\n\
             fi\n\
             while IFS= read -r line; do\n\
               id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9][0-9]*\\).*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"initialize\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"protocolVersion\":1}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"session/new\"'*)\n\
                   if [ \"${FAKE_LEGACY:-}\" = \"1\" ]; then\n\
                     printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"sessionId\":\"ses-gem\",\"models\":{\"currentModelId\":\"gemini-2.5-pro\",\"availableModels\":[{\"modelId\":\"gemini-2.5-pro\"},{\"modelId\":\"gemini-2.5-flash\"}]}}}\\n' \"$id\"\n\
                   else\n\
                     printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"sessionId\":\"ses-agy\",\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"gemini-4-neon\",\"options\":[{\"value\":\"gemini-4-neon\"},{\"value\":\"gemini-4-carbon\"}]},{\"id\":\"thought_level\",\"currentValue\":\"high\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"}]}]}}\\n' \"$id\"\n\
                   fi\n\
                   ;;\n\
                 *'\"value\":\"gemini-4-carbon\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"gemini-4-carbon\",\"options\":[{\"value\":\"gemini-4-neon\"},{\"value\":\"gemini-4-carbon\"}]},{\"id\":\"thought_level\",\"currentValue\":\"high\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
                 *'\"value\":\"low\"'*)\n\
                   printf '{\"jsonrpc\":\"2.0\",\"id\":%s,\"result\":{\"configOptions\":[{\"id\":\"model\",\"currentValue\":\"gemini-4-carbon\",\"options\":[{\"value\":\"gemini-4-neon\"},{\"value\":\"gemini-4-carbon\"}]},{\"id\":\"thought_level\",\"currentValue\":\"low\",\"options\":[{\"value\":\"low\"},{\"value\":\"high\"}]}]}}\\n' \"$id\"\n\
                   ;;\n\
               esac\n\
             done\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        struct PostMountHost {
            env: BTreeMap<String, String>,
        }
        impl Host for PostMountHost {
            fn harness(&self) -> crate::Harness {
                crate::Harness::Antigravity
            }
            fn told(&self) -> Told {
                Told::Prompt
            }
            fn serves(&self) -> &'static [&'static str] {
                &[]
            }
            fn thinking(&self) -> &'static str {
                "thought_level"
            }
            fn prepare_launch(
                &self,
                _asked: &Asked,
                _bare: Option<BareTools>,
            ) -> Result<LaunchPrep, String> {
                Ok(LaunchPrep {
                    env: self.env.clone(),
                    ..LaunchPrep::default()
                })
            }
        }

        // 1. Joined model-level name normalized post-mount even when host had no cached models.
        let host = PostMountHost {
            env: BTreeMap::new(),
        };
        let asked_joined = Asked {
            binary: script.clone(),
            act: "new".into(),
            model: Some("gemini-4-carbon-low".into()),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked_joined, None).await.unwrap();
        let (_session, opened, _lock) = open(&host, &asked_joined, &mut acp, &dir)
            .await
            .expect("joined model-level name normalizes against live configOptions");
        assert_eq!(current_option(&opened, "model"), Some("gemini-4-carbon"));
        assert_eq!(current_option(&opened, "thought_level"), Some("low"));
        acp.close().await;

        // 2. Unlisted model refused post-mount with MODEL_MISSING.
        let asked_missing = Asked {
            binary: script.clone(),
            act: "new".into(),
            model: Some("nonexistent-model".into()),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked_missing, None).await.unwrap();
        let err = open(&host, &asked_missing, &mut acp, &dir)
            .await
            .expect_err("missing model must refuse post-mount");
        assert!(
            err.starts_with(&format!("{}: ", refusal::MODEL_MISSING)),
            "expected model-missing, got: {err}"
        );
        acp.close().await;

        // 3. Unsupported thinking level refused post-mount with SELECTION_UNSUPPORTED.
        let asked_think = Asked {
            binary: script.clone(),
            act: "new".into(),
            model: Some("gemini-4-carbon".into()),
            thinking: Some("xhigh".into()),
            ..Asked::default()
        };
        let mut acp = Acp::open(&host, &asked_think, None).await.unwrap();
        let err = open(&host, &asked_think, &mut acp, &dir)
            .await
            .expect_err("unsupported thinking level must refuse post-mount");
        assert!(
            err.starts_with(&format!("{}: ", refusal::SELECTION_UNSUPPORTED)),
            "expected selection-unsupported, got: {err}"
        );
        acp.close().await;

        // 4. Legacy availableModels (Gemini) refuses unlisted model post-mount with MODEL_MISSING.
        let legacy_host = PostMountHost {
            env: BTreeMap::from([("FAKE_LEGACY".into(), "1".into())]),
        };
        let mut acp = Acp::open(&legacy_host, &asked_missing, None).await.unwrap();
        let err = open(&legacy_host, &asked_missing, &mut acp, &dir)
            .await
            .expect_err("legacy missing model must refuse post-mount");
        assert!(
            err.starts_with(&format!("{}: ", refusal::MODEL_MISSING)),
            "expected legacy model-missing, got: {err}"
        );
        acp.close().await;

        // 5. Signed-out ACP exit classifies as SIGNED_OUT post-mount.
        let signed_out_host = PostMountHost {
            env: BTreeMap::from([("FAKE_SIGNED_OUT".into(), "1".into())]),
        };
        let mut acp = Acp::open(&signed_out_host, &asked_joined, None)
            .await
            .unwrap();
        let err = open(&signed_out_host, &asked_joined, &mut acp, &dir)
            .await
            .expect_err("signed-out exit must refuse post-mount");
        assert!(
            err.starts_with(&format!("{SIGNED_OUT}: ")),
            "expected signed-out, got: {err}"
        );
        acp.close().await;

        let _ = std::fs::remove_dir_all(&dir);
    }
}
