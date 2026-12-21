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
    pub(crate) async fn open_thread(
        &self,
        server: &mut AppServer,
        method: &str,
        mut params: Value,
    ) -> Result<String, String> {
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
        let managed = params.get("permissions").and_then(Value::as_str) == Some(CLI_PROFILE);
        let opened = server.call(method, params).await.map_err(|e| e.to_string())?;
        if managed && (opened.pointer("/activePermissionProfile/id").and_then(Value::as_str) != Some(CLI_PROFILE)
            || opened.pointer("/sandbox/type").and_then(Value::as_str) != Some("workspaceWrite"))
        {
            return Err("Codex did not apply Steery's private CLI permissions".into());
        }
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
        Ok(thread.to_owned())
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.codex);
        for feature in ["apps", "plugins", "remote_plugin", "skill_mcp_dependency_install"] {
            command.arg("--disable").arg(feature);
        }
        command.stderr(Stdio::null());
        command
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
    let socket = match asked
        .steery_config
        .as_deref()
        .filter(|_| bare_system.is_none())
    {
        Some(config) => Some(ready_cli_socket(config).await),
        None => None,
    };
    let mut command = asked.command();
    if matches!(socket, Some(Ok(_))) {
        command.arg("--enable").arg("network_proxy");
    }
    let mut server = AppServer::open(command, true)
        .await
        .map_err(|e| e.to_string())?;
    let config = config_state(&mut server, place).await?;
    let sandbox = if bare_system.is_some() && asked.bare_tools == BareTools::None {
        Some("read-only")
    } else if config["sandbox_mode"].is_null() && config["default_permissions"].is_null() {
        Some("workspace-write")
    } else {
        None
    };
    let default_sandboxed_managed = bare_system.is_none()
        && asked.steery_config.is_some()
        && sandbox == Some("workspace-write")
        && config["sandbox_workspace_write"].is_null()
        && config["permissions"].is_null();
    let cli_socket = if default_sandboxed_managed {
        match socket {
            Some(Ok(path)) => {
                if config.pointer("/features/network_proxy") != Some(&Value::Bool(true)) {
                    server.close().await;
                    return Err(
                        "Codex did not enable network_proxy; refusing to launch a default \
                         sandboxed turn without Steery CLI transport"
                            .into(),
                    );
                }
                Some(path)
            }
            Some(Err(why)) => {
                server.close().await;
                return Err(format!(
                    "{why}; refusing to launch a default sandboxed turn without Steery CLI \
                     transport"
                ));
            }
            None => None,
        }
    } else {
        None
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
    let extra_config = match (bare.is_none(), asked.steery_config.as_deref()) {
        (true, Some(config)) => Some(steery_mcp(config, servers)?),
        _ => None,
    };
    let (method, mut params) = opening(
        &asked.act,
        asked.id.as_deref(),
        place,
        sandbox,
        bare,
        extra_config,
    )?;
    if let Some(socket) = cli_socket {
        private_cli(&mut params, &socket)?;
    }
    let thread = asked.open_thread(&mut server, method, params).await?;
    let mut current = start(
        &mut server,
        &thread,
        &words,
        asked.model.as_deref(),
        asked.thinking.as_deref(),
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
                hear(&mut server, &thread, &mut current, stream).await;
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
async fn hear(server: &mut AppServer, thread: &str, current: &mut String, mut stream: UnixStream) {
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
        Err(_) => match start(server, thread, &words, None, None).await {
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
fn steery_mcp(config: &Path, servers: Vec<String>) -> Result<Value, String> {
    let isolated = std::env::var_os("STEERY_ISOLATED_MCP_CONFIG").map(PathBuf::from);
    steery_mcp_with(config, servers, isolated.as_deref())
}

fn steery_mcp_with(
    config: &Path,
    servers: Vec<String>,
    isolated_file: Option<&Path>,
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
    let mut entry = if let Some(file) = isolated_file {
        let bytes = std::fs::read(file).map_err(|e| format!("cannot read session MCP settings: {e}"))?;
        let scoped: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let server = scoped.pointer("/mcpServers/steery").ok_or("missing Steery session endpoint")?;
        let url = server["url"].as_str().ok_or("missing Steery session address")?;
        if url.split('?').next().and_then(|base| base.strip_prefix("http://127.0.0.1:"))
            .and_then(|s| s.strip_suffix("/mcp")).and_then(|port| port.parse::<u16>().ok())
            .is_none_or(|port| port == 0) {
            return Err("invalid Steery runtime address".into());
        }
        let headers = server["headers"].as_object().ok_or("missing session headers")?;
        if headers.keys().any(|key| !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
            return Err("invalid session header".into());
        }
        crate::setup::mcp_entry(url, json!(headers), server["timeout"].as_u64())
    } else {
        let descriptor = std::fs::read(crate::setup::mcp_file(config))
            .map_err(|e| format!("cannot read Codex MCP settings: {e}"))?;
        serde_json::from_slice(&descriptor).map_err(|e| format!("invalid Codex MCP settings: {e}"))?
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

const CLI_PROFILE: &str = "steery-cli";
const CLI_SOCKET_CONNECT: Duration = Duration::from_millis(250);
const CLI_SOCKET_RETRY: Duration = Duration::from_millis(100);
const CLI_SOCKET_ATTEMPTS: usize = 3;

/// Verify Steery's private `cli.sock` exists, is owned and private to this user, and accepts
/// connections on both macOS and Linux. Retries briefly on missing/refused sockets to absorb
/// a runtime restart without masking an absent or outdated runtime.
async fn ready_cli_socket(config: &Path) -> Result<PathBuf, String> {
    let dir = config.canonicalize().map_err(|e| {
        format!(
            "Steery's config folder {} is unavailable ({e}); cannot verify cli.sock",
            config.display()
        )
    })?;
    let parent = dir
        .metadata()
        .map_err(|e| format!("cannot inspect Steery's config folder {} ({e})", dir.display()))?;
    let socket = dir.join("cli.sock");
    let min = steery_driver_common::program::runtime_minimum();
    let mut last_err = String::new();
    for attempt in 0..CLI_SOCKET_ATTEMPTS {
        match probe_cli_socket(&dir, &parent, &socket, min).await {
            Ok(()) => return Ok(socket),
            Err((retryable, message)) => {
                last_err = message;
                if !retryable || attempt + 1 == CLI_SOCKET_ATTEMPTS {
                    return Err(last_err);
                }
                tokio::time::sleep(CLI_SOCKET_RETRY).await;
            }
        }
    }
    Err(last_err)
}

async fn probe_cli_socket(
    dir: &Path,
    parent: &std::fs::Metadata,
    socket: &Path,
    min: &str,
) -> Result<(), (bool, String)> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let meta = match socket.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) => {
            let retryable = e.kind() == ErrorKind::NotFound;
            return Err((
                retryable,
                format!(
                    "Steery's private CLI socket {} is unavailable ({e}); start or update the \
                     Steery runtime to {min} or newer",
                    socket.display()
                ),
            ));
        }
    };
    if !meta.file_type().is_socket() {
        return Err((
            false,
            format!(
                "Steery's private CLI socket {} is not a Unix socket",
                socket.display()
            ),
        ));
    }
    if meta.uid() != parent.uid() || (meta.mode() | parent.mode()) & 0o077 != 0 {
        return Err((
            false,
            format!(
                "Steery's private CLI socket {} or its folder {} has unsafe ownership or \
                 permissions",
                socket.display(),
                dir.display()
            ),
        ));
    }
    match tokio::time::timeout(CLI_SOCKET_CONNECT, UnixStream::connect(socket)).await {
        Ok(Ok(_stream)) => Ok(()),
        Ok(Err(e)) => {
            let retryable = matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::NotFound);
            Err((
                retryable,
                format!(
                    "Steery's private CLI socket {} is not listening ({e}); start or update the \
                     Steery runtime to {min} or newer",
                    socket.display()
                ),
            ))
        }
        Err(_) => Err((
            true,
            format!(
                "Steery's private CLI socket {} did not accept a connection in time",
                socket.display()
            ),
        )),
    }
}

/// Codex applies socket rules through its network proxy. No destination domain
/// or local TCP address is allowed. Never turn on networking without that proxy.
fn private_cli(params: &mut Value, socket: &Path) -> Result<(), String> {
    let path = socket.to_str().ok_or("Steery's CLI socket path is not UTF-8")?;
    let object = params.as_object_mut().ok_or("invalid Codex thread request")?;
    object.remove("sandbox");
    params["permissions"] = json!(CLI_PROFILE);
    params["config"][format!("permissions.{CLI_PROFILE}")] = json!({
        "filesystem": {":root": "read", ":workspace_roots": "write", ":tmpdir": "write", ":slash_tmp": "write"},
        "network": {
            "enabled": true, "allow_local_binding": false, "allow_upstream_proxy": false,
            "domains": {}, "unix_sockets": {(path): "allow"}
        }
    });
    Ok(())
}

async fn config_state(server: &mut AppServer, place: &Path) -> Result<Value, String> {
    let read = server.call("config/read", json!({
        "cwd": place.to_string_lossy(), "includeLayers": false
    })).await.map_err(|e| e.to_string())?;
    read.get("config").filter(|config| config.is_object()).cloned()
        .ok_or_else(|| "Codex did not report its launch settings".to_owned())
}

/// A new worktree of the repository `cwd` is in, where Codex makes its own, and the folder
/// in it that `cwd` is (the worktree itself where that folder holds nothing the repository
/// tracks); none where `cwd` is in no repository.
async fn made(cwd: &Path) -> Result<Option<PathBuf>, String> {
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
    /// continue where the thread ran; each in the sandbox asked for, and none where none was.
    #[test]
    fn each_act_opens_its_thread() {
        let place = Path::new("/w");
        let (method, params) =
            opening("new", None, place, Some("workspace-write"), None, None).unwrap();
        assert_eq!(
            (method, params["sandbox"].as_str()),
            ("thread/start", Some("workspace-write"))
        );
        let (method, mut params) = opening(
            "new",
            None,
            place,
            Some("workspace-write"),
            None,
            Some(json!({"mcp_servers.steery.url": "http://127.0.0.1:7777/mcp"})),
        )
        .unwrap();
        private_cli(&mut params, Path::new("/private/cli.sock")).unwrap();
        assert_eq!(method, "thread/start");
        assert!(params.get("sandbox").is_none());
        assert_eq!(params["permissions"], CLI_PROFILE);
        let network = &params["config"]["permissions.steery-cli"]["network"];
        assert_eq!(network["unix_sockets"], json!({"/private/cli.sock": "allow"}));
        assert_eq!(network["domains"], json!({}));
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
        let (method, params) = opening(
            "continue",
            Some("t"),
            place,
            Some("workspace-write"),
            Some(("BARE", json!({"project_doc_max_bytes": 0}))),
            Some(json!({"mcp_servers.steery.url": "ignored"})),
        )
        .unwrap();
        assert_eq!(method, "thread/resume");
        assert!(params.get("cwd").is_none());
        assert_eq!(params["sandbox"], "workspace-write");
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
        )
        .unwrap();
        assert_eq!(cfg["mcp_servers.steery.enabled"], Value::Bool(true));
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
        )
        .unwrap();
        assert_eq!(
            scoped["mcp_servers.steery.url"],
            "http://127.0.0.1:8888/mcp?workspace=w1"
        );
        assert_eq!(scoped["mcp_servers.linear.enabled"], Value::Bool(false));
        assert_eq!(scoped["skills.bundled.enabled"], Value::Bool(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
