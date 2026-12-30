//! A Codex turn, run by this driver's own binary in its turn mode: the words on standard
//! input, an app server of Codex's own (`codex app-server`) spoken to — `thread/start`,
//! `thread/resume` or `thread/fork`, then `turn/start` with the words — every message it
//! sends written verbatim to standard output, and out once `turn/completed` says the
//! turn's last turn ended. Each workspace owns its background history. A
//! bare turn keeps only the hooks, the shell and its own system prompt ([`opening`]).
//!
//! While the turn runs, more words told on its inbox (a unix socket in the turn's folder)
//! go in the way the Codex app puts them: `turn/steer` into the turn running, or
//! `turn/start` for the next once it has ended; the caller reads back `heard`, or Codex's
//! words. Where the app server refuses, its line goes to standard error and the turn
//! fails. Codex makes a worktree in its app, not its app server, so one asked for is made
//! where Codex makes its own: `<CODEX_HOME>/worktrees/<4 hex>/<repository>`, detached at
//! `HEAD`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::start::{Command, Stdio};
use steery_sdk::wire::harness::{BareTools, HEARD};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

use crate::appserver::{self, AppServer};

/// How long a caller at the inbox has to finish writing its words.
const WORDS_WITHIN: Duration = Duration::from_secs(10);

/// What a turn is asked to do, as its command line says it. `bare`: the system prompt of
/// a bare turn (`start`'s `bare`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Asked {
    pub codex: PathBuf,
    pub act: String,
    pub id: Option<String>,
    pub rollout: Option<PathBuf>,
    pub worktree: bool,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub inbox: Option<PathBuf>,
    pub bare: Option<String>,
    pub bare_file: Option<PathBuf>,
    pub bare_tools: BareTools,
    pub door: Option<String>,
    pub steery_config: Option<PathBuf>,
    pub folder: Option<PathBuf>,
}

impl Asked {
    /// The arguments after `turn`.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![
            "--codex".to_owned(),
            self.codex.to_string_lossy().into_owned(),
            self.act.clone(),
        ];
        args.extend(self.id.clone());
        if let Some(path) = &self.rollout {
            args.push("--rollout".into());
            args.push(path.to_string_lossy().into_owned());
        }
        if self.worktree {
            args.push("--worktree".into());
        }
        for (flag, value) in [
            ("--model", &self.model),
            ("--thinking", &self.thinking),
            ("--bare", &self.bare),
            ("--door", &self.door),
        ] {
            if let Some(value) = value {
                args.push(flag.into());
                args.push(value.clone());
            }
        }
        if let Some(bare_file) = &self.bare_file {
            args.push("--bare-file".into());
            args.push(bare_file.to_string_lossy().into_owned());
        }
        if self.bare_tools == BareTools::None {
            args.push("--bare-tools".into());
            args.push("none".into());
        }
        if let Some(inbox) = &self.inbox {
            args.push("--inbox".into());
            args.push(inbox.to_string_lossy().into_owned());
        }
        if let Some(config) = &self.steery_config {
            args.push("--steery-config".into());
            args.push(config.to_string_lossy().into_owned());
        }
        if let Some(folder) = &self.folder {
            args.push("--folder".into());
            args.push(folder.to_string_lossy().into_owned());
        }
        args
    }

    pub fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut asked = Self::default();
        while let Some(arg) = args.next() {
            let mut value = |flag: &str| args.next().ok_or(format!("{flag} needs a value"));
            match arg.as_str() {
                "--codex" => asked.codex = PathBuf::from(value("--codex")?),
                "--rollout" => asked.rollout = Some(PathBuf::from(value("--rollout")?)),
                "--worktree" => asked.worktree = true,
                "--model" => asked.model = Some(value("--model")?),
                "--thinking" => asked.thinking = Some(value("--thinking")?),
                "--inbox" => asked.inbox = Some(PathBuf::from(value("--inbox")?)),
                "--bare" => asked.bare = Some(value("--bare")?),
                "--bare-file" => asked.bare_file = Some(PathBuf::from(value("--bare-file")?)),
                "--bare-tools" => {
                    asked.bare_tools = match value("--bare-tools")?.as_str() {
                        "shell" => BareTools::Shell,
                        "none" => BareTools::None,
                        other => return Err(format!("unexpected --bare-tools {other}")),
                    };
                }
                "--door" => asked.door = Some(value("--door")?),
                "--steery-config" => asked.steery_config = Some(PathBuf::from(value("--steery-config")?)),
                "--folder" => asked.folder = Some(PathBuf::from(value("--folder")?)),
                _ if asked.act.is_empty() => asked.act = arg,
                _ if asked.id.is_none() => asked.id = Some(arg),
                other => return Err(format!("unexpected argument {other}")),
            }
        }
        if asked.codex.as_os_str().is_empty() || asked.act.is_empty() {
            return Err("usage: turn --codex <binary> <continue|fork|new> [id] [--worktree] [--model m] [--thinking t] [--bare system] [--inbox path] [--steery-config path]".into());
        }
        Ok(asked)
    }
    // Resolve the native file before a turn switches accounts. Codex may otherwise resolve
    // the id against a different index. Never send input before the server confirms the id.
    pub(crate) async fn open_thread_state(
        &self,
        server: &mut AppServer,
        method: &str,
        mut params: Value,
    ) -> Result<(String, Option<String>, Option<String>), String> {
        if let Some(path) = &self.rollout {
            if self.act == "new" || !path.is_absolute() {
                return Err("invalid Codex history path".into());
            }
            let path = path.canonicalize().map_err(|e| e.to_string())?;
            if let Some(config) = &self.steery_config {
                let base = config.join("session-state");
                if base.exists() && path.starts_with(base.canonicalize().map_err(|e| e.to_string())?) {
                    let sessions = std::env::var_os("CODEX_HOME")
                        .map(PathBuf::from)
                        .ok_or("a workspace thread needs its turn home")?
                        .join("sessions")
                        .canonicalize()
                        .map_err(|e| e.to_string())?;
                    if !path.starts_with(sessions) {
                        return Err("Codex history belongs to another workspace".into());
                    }
                }
            }
            params["path"] = json!(path);
        }
        let opened = server.call(method, params).await.map_err(|e| e.to_string())?;
        let thread = opened.pointer("/thread/id").and_then(Value::as_str)
            .filter(|id| !id.is_empty()).ok_or("Codex did not name the thread")?;
        if let Some(source) = self.id.as_deref() {
            let parent = opened.pointer("/thread/forkedFromId").and_then(Value::as_str);
            let valid = match self.act.as_str() {
                "continue" => thread == source,
                "fork" => thread != source && parent == Some(source),
                _ => false,
            };
            if !valid {
                return Err("Codex returned an unexpected thread".into());
            }
        }
        let model = opened
            .pointer("/model")
            .or_else(|| opened.pointer("/thread/model"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        let effort = opened
            .pointer("/reasoningEffort")
            .or_else(|| opened.pointer("/effort"))
            .or_else(|| opened.pointer("/thread/reasoningEffort"))
            .or_else(|| opened.pointer("/thread/effort"))
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned);
        Ok((thread.to_owned(), model, effort))
    }

    pub(crate) fn command(&self) -> Result<Command, String> {
        let mut command = Command::new(&self.codex);
        for feature in ["apps", "plugins", "remote_plugin", "skill_mcp_dependency_install"] {
            command.arg("--disable").arg(feature);
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
            && home.is_absolute()
        {
            let target = self
                .folder
                .as_deref()
                .or_else(|| self.inbox.as_deref().and_then(Path::parent))
                .map(|dir| dir.join("home"));
            if let Some(target) = target
                && let Some(projected) =
                    steery_driver_common::isolation::project_home_without_agents(&home, &target)?
            {
                if std::env::var_os("CODEX_HOME").is_none_or(|v| v.is_empty())
                    && let Ok(root) = crate::home::root(&home)
                {
                    command.env("CODEX_HOME", root);
                }
                command.env("HOME", projected);
            }
        }
        command.stderr(Stdio::null());
        Ok(command)
    }

    pub(crate) fn bare_system(&self) -> Result<Option<String>, String> {
        if let Some(file) = &self.bare_file {
            return std::fs::read_to_string(file)
                .map(Some)
                .map_err(|e| format!("cannot read {}: {e}", file.display()));
        }
        Ok(self.bare.clone())
    }
}

/// Whether `requested` stays on the same model as `current` (omitting a model stays on
/// `current`; naming a model when `current` is unknown or differs counts as a switch).
pub(crate) fn same_model(requested: Option<&str>, current: Option<&str>) -> bool {
    match (requested, current) {
        (None, _) => true,
        (Some(picked), Some(prev)) => steery_sdk::model_match::same_model_liberal(picked, prev),
        (Some(_), None) => false,
    }
}

/// Resolve `(model, thinking)` from an explicit request and the thread's opened state:
/// explicit picks always win, while `opened_effort` carries over only when the model did
/// not change (`same_model`), matching `Runs::resuming`.
pub(crate) fn resolve_selection(
    requested_model: Option<String>,
    requested_thinking: Option<String>,
    opened_model: Option<String>,
    opened_effort: Option<String>,
) -> (Option<String>, Option<String>) {
    let same = same_model(requested_model.as_deref(), opened_model.as_deref());
    let model = requested_model.or(opened_model);
    let thinking = requested_thinking.or_else(|| same.then_some(opened_effort).flatten());
    (model, thinking)
}

/// Run one turn; the error is the line for standard error.
pub async fn run(asked: Asked) -> Result<(), String> {
    if asked.door.is_some() {
        return crate::door::keep(asked).await;
    }
    let mut words = String::new();
    tokio::io::stdin()
        .read_to_string(&mut words)
        .await
        .map_err(|e| format!("cannot read the words: {e}"))?;
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read where the turn runs: {e}"))?;
    let place = match asked.worktree && asked.act != "continue" {
        true => made(&cwd).await?,
        false => None,
    };
    let place = place.as_deref().unwrap_or(&cwd);
    let bare_system = asked.bare_system()?;
    let command = asked.command()?;
    let mut server = AppServer::open(command, true)
        .await
        .map_err(|e| e.to_string())?;
    let config = config_state(&mut server, place).await?;
    // Steery governs managed turns one layer above harnesses (prose policies, policy.check,
    // and gateway custody) with no harness-layer OS sandbox or approval wall, matching Claude
    // Code and Antigravity. Only explicit bare read-only/shell helper turns stay sandboxed.
    let sandbox = match (bare_system.is_some(), asked.bare_tools) {
        (true, BareTools::None) => Some("read-only"),
        (true, BareTools::Shell) => Some("workspace-write"),
        (false, _) => Some("danger-full-access"),
    };
    let bare = match &bare_system {
        Some(system) => Some((
            system.as_str(),
            crate::drive::bare_config(&asked.codex, place, asked.bare_tools)
                .await
                .map_err(|e| e.to_string())?,
        )),
        None => None,
    };
    let servers = config.get("mcp_servers").and_then(Value::as_object)
        .map(|servers| servers.keys().cloned().collect()).unwrap_or_default();
    let session_id = asked.id.as_deref().filter(|_| asked.act == "continue");
    let extra_config = match (bare.is_none(), asked.steery_config.as_deref()) {
        (true, Some(config)) => Some(steery_mcp(config, servers, session_id)?),
        _ => None,
    };
    let (method, params) = opening(
        &asked.act,
        asked.id.as_deref(),
        place,
        sandbox,
        bare,
        extra_config,
    )?;
    let (thread, opened_model, opened_effort) =
        asked.open_thread_state(&mut server, method, params).await?;
    let (effective_model, effective_thinking) =
        resolve_selection(asked.model, asked.thinking, opened_model, opened_effort);
    let mut current = start(
        &mut server,
        &thread,
        &words,
        effective_model.as_deref(),
        effective_thinking.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    // Bound once the thread is named: words heard before that would have no turn to go
    // into. A turn that cannot bind runs with no inbox.
    let heard = asked
        .inbox
        .as_ref()
        .and_then(|path| UnixListener::bind(path).ok());
    loop {
        let message = tokio::select! {
            message = server.recv() => message.map_err(|e| e.to_string())?,
            Ok((stream, _)) = accept(heard.as_ref()) => {
                hear(
                    &mut server,
                    &thread,
                    &mut current,
                    effective_model.as_deref(),
                    effective_thinking.as_deref(),
                    stream,
                )
                .await;
                continue;
            }
        };
        if ends(&message, &thread, &current) {
            break;
        }
    }
    // The inbox closes before the app server does: words told from here on are told to a
    // turn that is ending.
    drop(heard);
    if let Some(inbox) = &asked.inbox {
        let _ = std::fs::remove_file(inbox);
    }
    server.close().await;
    Ok(())
}

/// Start a turn in the thread with the words, and name it.
async fn start(
    server: &mut AppServer,
    thread: &str,
    words: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<String, appserver::Failed> {
    let started = server
        .call("turn/start", turn_start(thread, words, model, effort))
        .await?;
    started
        .pointer("/turn/id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(appserver::Failed::Ended)
}

/// `turn/start` of the words in the thread, on the `model` and `effort` picked, and
/// nothing of either where nothing was.
pub(crate) fn turn_start(
    thread: &str,
    words: &str,
    model: Option<&str>,
    effort: Option<&str>,
) -> Value {
    let mut request = json!({"threadId": thread, "input": appserver::said(words)});
    if let Some(model) = model {
        request["model"] = json!(model);
    }
    if let Some(effort) = effort {
        request["effort"] = json!(effort);
    }
    request
}

async fn accept(
    heard: Option<&UnixListener>,
) -> std::io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
    match heard {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// Words told on the inbox: steered into the turn running, or a turn of their own when
/// that one has ended. The caller hears `heard`, or what the app server said.
async fn hear(
    server: &mut AppServer,
    thread: &str,
    current: &mut String,
    model: Option<&str>,
    effort: Option<&str>,
    mut stream: UnixStream,
) {
    let mut words = String::new();
    let read = tokio::time::timeout(WORDS_WITHIN, stream.read_to_string(&mut words)).await;
    if !matches!(read, Ok(Ok(_))) || words.trim().is_empty() {
        return;
    }
    let steered = server
        .call(
            "turn/steer",
            json!({"threadId": thread, "expectedTurnId": current, "input": appserver::said(&words)}),
        )
        .await;
    let answer = match steered {
        Ok(_) => HEARD.to_owned(),
        Err(_) => match start(server, thread, &words, model, effort).await {
            Ok(next) => {
                *current = next;
                HEARD.to_owned()
            }
            Err(error) => error.to_string(),
        },
    };
    let _ = stream.write_all(answer.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Whether a message is `turn/completed` for the turn the driver waits on.
fn ends(message: &Value, thread: &str, turn: &str) -> bool {
    message.get("method").and_then(Value::as_str) == Some("turn/completed")
        && message.pointer("/params/threadId").and_then(Value::as_str) == Some(thread)
        && message.pointer("/params/turn/id").and_then(Value::as_str) == Some(turn)
}

/// The request that opens the thread for an act, in `place`, in the `sandbox` named, and
/// for a bare turn on its system prompt alone (`baseInstructions`, which replaces Codex's
/// own) and its configuration ([`crate::drive::bare_config`]): the same for a start, a
/// fork and a resume. For a managed turn,
/// `extra_config` binds Steery's MCP server to this thread.
pub(crate) fn opening(
    act: &str,
    id: Option<&str>,
    place: &Path,
    sandbox: Option<&str>,
    bare: Option<(&str, Value)>,
    extra_config: Option<Value>,
) -> Result<(&'static str, Value), String> {
    let cwd = place.to_string_lossy();
    let (method, mut params) = match (act, id) {
        ("new", _) => ("thread/start", json!({"cwd": cwd})),
        ("fork", Some(id)) => (
            "thread/fork",
            json!({"threadId": id, "cwd": cwd, "excludeTurns": true}),
        ),
        ("continue", Some(id)) => (
            "thread/resume",
            json!({"threadId": id, "excludeTurns": true}),
        ),
        (act, None) => return Err(format!("a {act} must name the conversation it acts on")),
        (act, Some(_)) => return Err(format!("Codex does not run a {act}")),
    };
    if let Some(sandbox) = sandbox {
        params["sandbox"] = json!(sandbox);
    }
    if bare.is_none() {
        params["approvalPolicy"] = json!("never");
    }
    if let Some((system, config)) = bare {
        params["baseInstructions"] = json!(system);
        params["config"] = config;
    } else if let Some(config) = extra_config {
        params["config"] = config;
    }
    Ok((method, params))
}

/// Bind the runtime's current loopback endpoint to the turn and strip all user-world MCP servers,
/// skills, and instructions so managed Codex turns run on the bare engine plus Steery alone.
pub(crate) fn steery_mcp(
    config: &Path,
    servers: Vec<String>,
    session_id: Option<&str>,
) -> Result<Value, String> {
    let isolated = std::env::var_os(steery_driver_common::mcp::ISOLATED_MCP_CONFIG_ENV)
        .map(PathBuf::from);
    steery_mcp_with(config, servers, isolated.as_deref(), session_id)
}

fn steery_mcp_with(
    config: &Path,
    servers: Vec<String>,
    isolated_file: Option<&Path>,
    session_id: Option<&str>,
) -> Result<Value, String> {
    let mut flat = serde_json::Map::from_iter([
        ("project_doc_max_bytes".to_owned(), Value::from(0)),
        ("developer_instructions".to_owned(), Value::from("")),
        ("skills.bundled.enabled".to_owned(), Value::from(false)),
        ("skills.include_instructions".to_owned(), Value::from(false)),
    ]);
    for name in servers.into_iter().filter(|name| name != "steery") {
        crate::drive::server_name(&name).map_err(|error| error.to_string())?;
        flat.insert(format!("mcp_servers.{name}.enabled"), Value::Bool(false));
    }
    let mut entry = if let Some(mut iso) =
        steery_driver_common::mcp::isolated_steery_mcp_from(isolated_file)?
    {
        steery_driver_common::mcp::merge_session_headers(&mut iso.headers, "codex", session_id);
        let headers: serde_json::Map<String, Value> = iso
            .headers
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        crate::setup::mcp_entry(&iso.url, Value::Object(headers), iso.timeout)
    } else {
        let descriptor = std::fs::read(crate::setup::mcp_file(config))
            .map_err(|e| format!("cannot read Codex MCP settings: {e}"))?;
        let mut parsed: Value = serde_json::from_slice(&descriptor)
            .map_err(|e| format!("invalid Codex MCP settings: {e}"))?;
        if let Some(obj) = parsed.as_object_mut() {
            steery_driver_common::mcp::apply_session_headers_object(
                obj,
                "http_headers",
                "codex",
                session_id,
            );
        }
        parsed
    };
    let entry = entry.as_object_mut().ok_or("invalid Steery MCP descriptor")?;
    entry.insert("enabled".to_owned(), Value::Bool(true));
    flatten_dotted("mcp_servers.steery", entry, &mut flat);
    Ok(Value::Object(flat))
}

fn flatten_dotted(
    prefix: &str,
    object: &serde_json::Map<String, Value>,
    out: &mut serde_json::Map<String, Value>,
) {
    for (key, value) in object {
        let dotted = format!("{prefix}.{key}");
        match value {
            Value::Object(nested) => flatten_dotted(&dotted, nested, out),
            other => {
                out.insert(dotted, other.clone());
            }
        }
    }
}

pub(crate) async fn config_state(server: &mut AppServer, place: &Path) -> Result<Value, String> {
    let read = server.call("config/read", json!({
        "cwd": place.to_string_lossy(), "includeLayers": false
    })).await.map_err(|e| e.to_string())?;
    read.get("config").filter(|config| config.is_object()).cloned()
        .ok_or_else(|| "Codex did not report its launch settings".to_owned())
}

/// A new worktree of the repository `cwd` is in, where Codex makes its own, and the folder
/// in it that `cwd` is (the worktree itself where that folder holds nothing the repository
/// tracks); none where `cwd` is in no repository.
pub(crate) async fn made(cwd: &Path) -> Result<Option<PathBuf>, String> {
    let Some(top) = git(cwd, &["rev-parse", "--show-toplevel"]).await.map(PathBuf::from) else {
        return Ok(None);
    };
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or("HOME is not set")?;
    let root = crate::home::root(&home)?;
    let name = top.file_name().ok_or("the repository has no name")?;
    let slot = uuid::Uuid::now_v7().simple().to_string();
    let dir = root
        .join("worktrees")
        .join(&slot[slot.len() - 4..])
        .join(name);
    let dir_arg = dir.to_string_lossy().into_owned();
    git(&top, &["worktree", "add", "--detach", &dir_arg, "HEAD"])
        .await
        .ok_or_else(|| format!("cannot make a worktree at {dir_arg}"))?;
    let within = cwd
        .canonicalize()
        .ok()
        .and_then(|cwd| {
            let top = top.canonicalize().ok()?;
            cwd.strip_prefix(top).ok().map(Path::to_path_buf)
        })
        .unwrap_or_default();
    let inside = dir.join(within);
    Ok(Some(if inside.is_dir() { inside } else { dir }))
}

/// What `git` said on standard output, where it succeeded.
async fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output_async()
        .await
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The act opens the thread it names: a fork or a new one in the place given, a
    /// continue where the thread ran; managed turns open unrestricted with `approvalPolicy: never`,
    /// while bare turns keep their explicit sandbox and system prompt.
    #[test]
    fn each_act_opens_its_thread() {
        let place = Path::new("/w");
        let (method, params) =
            opening("new", None, place, Some("danger-full-access"), None, None).unwrap();
        assert_eq!(
            (
                method,
                params["sandbox"].as_str(),
                params["approvalPolicy"].as_str(),
            ),
            ("thread/start", Some("danger-full-access"), Some("never"))
        );
        let (method, params) = opening(
            "new",
            None,
            place,
            Some("danger-full-access"),
            None,
            Some(json!({"mcp_servers.steery.url": "http://127.0.0.1:7777/mcp"})),
        )
        .unwrap();
        assert_eq!(method, "thread/start");
        assert_eq!(params["sandbox"], "danger-full-access");
        assert_eq!(params["approvalPolicy"], "never");
        assert!(params.get("permissions").is_none());
        assert_eq!(
            params["config"]["mcp_servers.steery.url"],
            "http://127.0.0.1:7777/mcp"
        );
        let (method, params) = opening("fork", Some("t"), place, None, None, None).unwrap();
        assert_eq!(
            (method, params["cwd"].as_str()),
            ("thread/fork", Some("/w"))
        );
        assert!(params.get("sandbox").is_none());
        assert_eq!(params["approvalPolicy"], "never");
        let (method, params) = opening(
            "continue",
            Some("t"),
            place,
            Some("read-only"),
            Some(("BARE", json!({"project_doc_max_bytes": 0}))),
            Some(json!({"mcp_servers.steery.url": "ignored"})),
        )
        .unwrap();
        assert_eq!(method, "thread/resume");
        assert!(params.get("cwd").is_none());
        assert_eq!(params["sandbox"], "read-only");
        assert!(params.get("approvalPolicy").is_none());
        assert_eq!(params["baseInstructions"], "BARE");
        assert_eq!(params["config"]["project_doc_max_bytes"], 0);
        assert!(params["config"].get("mcp_servers.steery.url").is_none());
        assert!(opening("continue", None, place, None, None, None).is_err());
        assert!(opening("hand", Some("t"), place, None, None, None).is_err());
    }

    #[test]
    fn a_turn_s_command_line_reads_back() {
        let asked = Asked {
            codex: "/bin/codex".into(),
            act: "fork".into(),
            id: Some("t".into()),
            worktree: true,
            model: Some("gpt-6".into()),
            thinking: Some("high".into()),
            inbox: Some("/f/inbox".into()),
            bare: Some("Answer only: BARE".into()),
            bare_file: Some("/f/bare-system.txt".into()),
            bare_tools: BareTools::None,
            door: Some("ws://127.0.0.1:7777/door".into()),
            steery_config: Some("/home/a/.config/steery".into()),
            folder: Some("/f".into()),
            rollout: Some("/history/thread.jsonl".into()),
        };
        assert_eq!(Asked::parse(asked.args().into_iter()).unwrap(), asked);
        assert!(Asked::parse(["new".to_owned()].into_iter()).is_err());
    }

    #[test]
    fn a_turn_ends_on_its_own_completion() {
        let done = json!({"method": "turn/completed", "params": {"threadId": "t", "turn": {"id": "u", "status": "completed"}}});
        assert!(ends(&done, "t", "u"));
        assert!(!ends(&done, "t", "v"));
    }

    #[test]
    fn a_turn_starts_on_what_its_person_picked() {
        let asked = turn_start("th", "go", None, None);
        assert!(asked.get("model").is_none() && asked.get("effort").is_none());
        let started = turn_start("th", "go", Some("gpt-6-sol"), Some("xhigh"));
        assert_eq!(
            (&started["threadId"], &started["model"], &started["effort"]),
            (&json!("th"), &json!("gpt-6-sol"), &json!("xhigh"))
        );
    }

    #[test]
    fn managed_turn_strips_user_mcps_skills_and_instructions_without_isolated_env() {
        let dir = std::env::temp_dir().join(format!("steery-codex-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mcp = crate::setup::mcp_file(&dir);
        std::fs::create_dir_all(mcp.parent().unwrap()).unwrap();
        std::fs::write(
            &mcp,
            serde_json::to_vec(&crate::setup::mcp_entry(
                "http://127.0.0.1:7777/mcp",
                json!({"Steery-Harness": "codex"}),
                Some(120),
            ))
            .unwrap(),
        )
        .unwrap();

        let cfg = steery_mcp_with(
            &dir,
            vec!["steery".into(), "linear".into(), "slack-personal".into()],
            None,
            Some("thr-codex-1"),
        )
        .unwrap();
        assert_eq!(cfg["mcp_servers.steery.enabled"], Value::Bool(true));
        assert_eq!(
            cfg["mcp_servers.steery.http_headers.Steery-Harness"],
            "codex"
        );
        assert_eq!(
            cfg["mcp_servers.steery.http_headers.Steery-External-Id"],
            "thr-codex-1"
        );
        assert_eq!(cfg["mcp_servers.linear.enabled"], Value::Bool(false));
        assert_eq!(cfg["mcp_servers.slack-personal.enabled"], Value::Bool(false));
        assert_eq!(cfg["skills.bundled.enabled"], Value::Bool(false));
        assert_eq!(cfg["skills.include_instructions"], Value::Bool(false));
        assert_eq!(cfg["developer_instructions"], Value::from(""));
        assert_eq!(cfg["project_doc_max_bytes"], Value::from(0));

        let iso = dir.join("isolated-mcp.json");
        std::fs::write(
            &iso,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:8888/mcp?workspace=w1","headers":{"Steery-Harness":"codex"},"timeout":90}}}"#,
        )
        .unwrap();
        let scoped = steery_mcp_with(
            &dir,
            vec!["steery".into(), "linear".into()],
            Some(&iso),
            Some("thr-codex-2"),
        )
        .unwrap();
        assert_eq!(
            scoped["mcp_servers.steery.url"],
            "http://127.0.0.1:8888/mcp?workspace=w1"
        );
        assert_eq!(
            scoped["mcp_servers.steery.http_headers.Steery-Harness"],
            "codex"
        );
        assert_eq!(
            scoped["mcp_servers.steery.http_headers.Steery-External-Id"],
            "thr-codex-2"
        );
        assert_eq!(scoped["mcp_servers.steery.tool_timeout_sec"], json!(90));
        assert_eq!(scoped["mcp_servers.linear.enabled"], Value::Bool(false));
        assert_eq!(scoped["skills.bundled.enabled"], Value::Bool(false));
        // Missing or corrupt STEERY_ISOLATED_MCP_CONFIG fails closed.
        assert!(steery_mcp_with(&dir, vec![], Some(&dir.join("missing.json")), None).is_err());
        assert!(steery_mcp_with(&dir, vec![], Some(Path::new("")), None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_selection_enforces_same_model_thinking_preservation() {
        // Omitted model keeps opened model and opened effort.
        let (m, t) = resolve_selection(
            None,
            None,
            Some("gpt-5.4".into()),
            Some("xhigh".into()),
        );
        assert_eq!(m.as_deref(), Some("gpt-5.4"));
        assert_eq!(t.as_deref(), Some("xhigh"));

        // Same model (liberal match) preserves opened effort.
        let (m, t) = resolve_selection(
            Some("openai/gpt-5.4".into()),
            None,
            Some("gpt-5.4".into()),
            Some("xhigh".into()),
        );
        assert_eq!(m.as_deref(), Some("openai/gpt-5.4"));
        assert_eq!(t.as_deref(), Some("xhigh"));

        // Switching to a different model does not leak the old model's effort.
        let (m, t) = resolve_selection(
            Some("gpt-5.4-mini".into()),
            None,
            Some("gpt-5.4".into()),
            Some("xhigh".into()),
        );
        assert_eq!(m.as_deref(), Some("gpt-5.4-mini"));
        assert_eq!(t, None);

        // Explicit model with unknown opened model does not leak opened effort.
        let (m, t) = resolve_selection(
            Some("gpt-5.4-mini".into()),
            None,
            None,
            Some("xhigh".into()),
        );
        assert_eq!(m.as_deref(), Some("gpt-5.4-mini"));
        assert_eq!(t, None);

        // Explicit thinking always wins, even on a model switch.
        let (m, t) = resolve_selection(
            Some("gpt-5.4-mini".into()),
            Some("medium".into()),
            Some("gpt-5.4".into()),
            Some("xhigh".into()),
        );
        assert_eq!(m.as_deref(), Some("gpt-5.4-mini"));
        assert_eq!(t.as_deref(), Some("medium"));
    }
}
