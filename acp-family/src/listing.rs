//! `listing`: a harness's models as its ACP server offers them, in a session opened only to
//! read them. The session's `model` config option lists each model, the one it runs now
//! first. A harness offers each model its own thinking levels (Antigravity's Orchestrators
//! have none), so each other model is picked in turn
//! and the levels its thinking option offers then are read. The session is ended again, so
//! the harness keeps nothing of it.
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use steery_driver_common::program::helper;
use steery_sdk::Error;
use steery_sdk::start::Stdio;
use steery_sdk::wire::harness::Model;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::unix::pipe::{Receiver as ChildStdout, Sender as ChildStdin};

/// How long a harness's ACP server has to open the session that lists its models.
const WITHIN: Duration = Duration::from_secs(30);

/// The config option of a session that picks its model.
const MODEL: &str = "model";

/// A harness's ACP server, as a listing asks it.
pub struct Server<'a> {
    /// Its command, as a refusal names it: `` `agy acp` ``.
    pub named: &'a str,
    pub binary: &'a Path,
    /// Extra arguments appended after `acp` (for example `--gemini-dir <isolated>`).
    pub args: &'a [&'a OsStr],
    pub env: &'a [(&'a str, &'a OsStr)],
    /// Its config option that picks a session's thinking level.
    pub thinking: &'a str,
    /// The request that ends a session: Antigravity's `session/close`.
    pub end: &'a str,
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The server's answer to the new session, and the levels of each model picked in it.
pub struct Opened {
    pub answer: Value,
    levels: BTreeMap<String, Vec<String>>,
}

impl Opened {
    /// The models of the session: the options of its `model` config option, its
    /// `currentValue` first with the session's own thinking options, each other model with
    /// the levels offered once it was picked.
    pub fn models(&self, thinking: &str) -> Vec<Model> {
        let options = &self.answer["result"]["configOptions"];
        let own: Vec<String> = values(option(options, thinking))
            .into_iter()
            .map(|(value, _)| value)
            .collect();
        let model = option(options, MODEL);
        let current = model.and_then(|model| model["currentValue"].as_str());
        let mut models: Vec<Model> = values(model)
            .into_iter()
            .map(|(model, label)| Model {
                thinking: self.levels.get(&model).unwrap_or(&own).clone(),
                model,
                provider: None,
                label,
                cost: None,
                runs: Vec::new(),
                access: None,
            })
            .collect();
        if let Some(at) = current.and_then(|current| models.iter().position(|m| m.model == current))
        {
            let first = models.remove(at);
            models.insert(0, first);
        }
        models
    }
}

/// Start the server in a folder of its own, initialize it, ask for a new session, pick each
/// of its other models in turn, and end that session again, all within [`WITHIN`].
pub async fn open(server: &Server<'_>) -> Result<Opened, Error> {
    tokio::time::timeout(WITHIN, opened(server))
        .await
        .map_err(|_| {
            steery_driver_common::outcome::unclassified(format!(
                "{} opened no session within {} s",
                server.named,
                WITHIN.as_secs()
            ))
        })?
}

async fn opened(server: &Server<'_>) -> Result<Opened, Error> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let failed = |e: std::io::Error| {
        steery_driver_common::outcome::unclassified(format!("{} did not run: {e}", server.named))
    };
    let stem = server.binary.file_stem().unwrap_or(OsStr::new("acp"));
    let cwd = TempDir(std::env::temp_dir().join(format!(
        "steery-{}-models-{}-{}",
        stem.to_string_lossy(),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
    )));
    steery_driver_common::fs::create_dir_0700(&cwd.0).map_err(failed)?;
    let mut command = helper(server.binary);
    command
        .arg("acp")
        .args(server.args)
        .envs(server.env.iter().copied())
        .current_dir(&cwd.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn_async().map_err(failed)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failed(std::io::ErrorKind::BrokenPipe.into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| failed(std::io::ErrorKind::BrokenPipe.into()))?;
    let mut acp = Acp {
        named: server.named,
        stdin: &mut stdin,
        lines: BufReader::new(stdout).lines(),
    };
    let mut answer = acp
        .ask(
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )
        .await?;
    if answer.get("error").is_none() {
        answer = acp
            .ask(
                2,
                "session/new",
                json!({"cwd": cwd.0.to_string_lossy(), "mcpServers": []}),
            )
            .await?;
    }
    let mut levels = BTreeMap::new();
    if let Some(session) = answer.pointer("/result/sessionId").cloned() {
        let picked = answer["result"]["configOptions"].clone();
        let current = option(&picked, MODEL).and_then(|model| model["currentValue"].as_str());
        let others: Vec<String> = values(option(&picked, MODEL))
            .into_iter()
            .map(|(model, _)| model)
            .filter(|model| Some(model.as_str()) != current)
            .collect();
        for (id, model) in (3..).zip(others) {
            let set = acp
                .ask(
                    id,
                    "session/set_config_option",
                    json!({"sessionId": session, "configId": MODEL, "value": model}),
                )
                .await?;
            let thinking = values(option(&set["result"]["configOptions"], server.thinking));
            levels.insert(
                model,
                thinking.into_iter().map(|(level, _)| level).collect(),
            );
        }
        let ended = acp
            .ask(0, server.end, json!({"sessionId": session}))
            .await?;
        if let Some(error) = ended.get("error") {
            return Err(steery_driver_common::outcome::failed(format!(
                "{} kept the session it listed models in: {error}",
                server.named
            )));
        }
    }
    drop(acp);
    drop(stdin);
    let _ = child.kill().await;
    Ok(Opened { answer, levels })
}

/// The server as a listing speaks to it.
struct Acp<'a> {
    named: &'a str,
    stdin: &'a mut ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Acp<'_> {
    /// Send one request and read lines until its answer.
    async fn ask(&mut self, id: u64, method: &str, params: Value) -> Result<Value, Error> {
        let named = self.named;
        let failed = |e: std::io::Error| {
            steery_driver_common::outcome::unclassified(format!("{named} did not run: {e}"))
        };
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(failed)?;
        loop {
            let Some(line) = self.lines.next_line().await.map_err(failed)? else {
                return Err(steery_driver_common::outcome::unclassified(format!("{named} closed before it answered")));
            };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message.get("method").is_none() && message["id"] == id {
                return Ok(message);
            }
        }
    }
}

/// The config option `id` of a session's options.
fn option<'a>(options: &'a Value, id: &str) -> Option<&'a Value> {
    options
        .as_array()
        .into_iter()
        .flatten()
        .find(|option| option["id"] == id)
}

/// The values of a select config option, each with its name.
fn values(option: Option<&Value>) -> Vec<(String, Option<String>)> {
    option
        .and_then(|option| option["options"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|value| {
            Some((
                value["value"].as_str()?.to_owned(),
                value["name"].as_str().map(str::to_owned),
            ))
        })
        .collect()
}
