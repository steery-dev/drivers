//! A Codex turn, run by this driver's own binary in its turn mode: the words on standard
//! input, an app server of Codex's own (`codex app-server`) spoken to — `thread/start`,
//! `thread/resume` or `thread/fork`, then `turn/start` with the words — every message it
//! sends written verbatim to standard output, and out once `turn/completed` says the
//! turn's last turn ended. What runs is the conversation the Codex app would have run: the
//! person's configuration, MCP servers, hooks and skills; it is in the app's sidebar. A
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
    let mut command = Command::new(&asked.codex);
    command.stderr(Stdio::null());
    let mut server = AppServer::open(command, true)
        .await
        .map_err(|e| e.to_string())?;
    let bare_system = asked.bare_system()?;
    let (mut sandbox, has_global_mcp) = config_state(&mut server, place, bare_system.is_some()).await;
    if bare_system.is_some() && asked.bare_tools == BareTools::None {
        sandbox = Some("read-only");
    }
    let bare = match &bare_system {
        Some(system) => Some((
            system.as_str(),
            crate::drive::bare_config(&asked.codex, place, asked.bare_tools)
                .await
                .map_err(|e| e.to_string())?,
        )),
        None => None,
    };
    let extra_config = match (bare.is_none() && !has_global_mcp, asked.steery_config.as_deref()) {
        (true, Some(config)) => load_steery_mcp(config),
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
    let opened = server
        .call(method, params)
        .await
        .map_err(|e| e.to_string())?;
    let thread = opened
        .pointer("/thread/id")
        .and_then(Value::as_str)
        .ok_or("the app server named no thread")?
        .to_owned();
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
/// fork and a resume. For a non-bare turn when global `mcp_servers.steery` is absent,
/// `extra_config` injects Steery's MCP server per-thread.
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

/// Read `<config>/codex/mcp.json` and flatten it into Codex dotted override keys under
/// `mcp_servers.steery.*` for `thread/start`, `thread/resume`, and `thread/fork`.
fn load_steery_mcp(config: &Path) -> Option<Value> {
    let raw: Value = serde_json::from_slice(&std::fs::read(crate::setup::mcp_file(config)).ok()?)
        .ok()?;
    let object = raw.as_object()?;
    let mut flat = serde_json::Map::new();
    flatten_dotted("mcp_servers.steery", object, &mut flat);
    (!flat.is_empty()).then_some(Value::Object(flat))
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

/// The sandbox a turn asks for and whether Codex's config already defines
/// `mcp_servers.steery`: none where the person's configuration, as Codex reads it
/// for `place`, names one, else `workspace-write`, the sandbox Codex gives a project its
/// person trusts and the Codex app gives each thread it starts. Without it Codex runs a
/// folder nobody trusted in its `read-only` sandbox, and the turn writes nothing (2026-11-08:
/// asked to write a file, a Steery turn wrote nothing in 3 of 3 tries). A `bare` turn
/// needs the network for `steery`, which only `workspace-write` (with its network on) and
/// `danger-full-access` give: it takes `workspace-write` over any other the person named.
async fn config_state(
    server: &mut AppServer,
    place: &Path,
    bare: bool,
) -> (Option<&'static str>, bool) {
    let Ok(read) = server
        .call(
            "config/read",
            json!({"cwd": place.to_string_lossy(), "includeLayers": false}),
        )
        .await
    else {
        return (None, false);
    };
    let has_mcp = read.pointer("/config/mcp_servers/steery").is_some();
    let sandbox = match read.pointer("/config/sandbox_mode").and_then(Value::as_str) {
        None => Some("workspace-write"),
        Some("danger-full-access") => None,
        Some(_) => bare.then_some("workspace-write"),
    };
    (sandbox, has_mcp)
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
        let (method, params) = opening(
            "new",
            None,
            place,
            None,
            None,
            Some(json!({"mcp_servers.steery.url": "http://127.0.0.1:7777/mcp"})),
        )
        .unwrap();
        assert_eq!(method, "thread/start");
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
}
