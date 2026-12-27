//! What drive's methods read alike across the family: a turn's launch plan, its output's
//! lines, the receipt of words, a stop that cannot reach outside the turn, and the terminal.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::Value;
use steery_driver_common::receipt::{DELIVERED, marked};
use steery_driver_common::runs::Runs;
use steery_sdk::wire::harness::{
    Act, BareTools, Ended, Holder, Launch, Model, Receipt, Start, Stdin, Stop, Stopped, Stream,
    TurnLine, TurnRead, TurnState,
};
use steery_sdk::{Error, refusal};

use super::Asked;

/// The model each run's lines last said its session runs on.
static MODELS: LazyLock<Mutex<Runs<Option<String>>>> = LazyLock::new(Default::default);

/// The model that the lines of the run `turn` read so far last said its session runs on.
pub fn model(turn: &str) -> Option<String> {
    MODELS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .of(turn)
        .clone()
}

/// The model that an ACP line says the session runs on: an answer's model config option
/// (`configOptions`) or `models.currentModelId`, or the turn's own request that picks one
/// (`session/set_config_option` of `model`, `session/set_model`).
fn runs_on(line: &Value, method: Option<&str>) -> Option<String> {
    let picked = match method {
        None => line
            .pointer("/result/configOptions")
            .and_then(Value::as_array)
            .and_then(|options| {
                options
                    .iter()
                    .find(|option| option.get("id").and_then(Value::as_str) == Some("model"))
            })
            .and_then(|option| option.get("currentValue"))
            .or_else(|| line.pointer("/result/models/currentModelId")),
        Some("session/set_config_option")
            if line.pointer("/params/configId").and_then(Value::as_str) == Some("model") =>
        {
            line.pointer("/params/value")
        }
        Some("session/set_model") => line.pointer("/params/modelId"),
        Some(_) => None,
    };
    picked
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

/// The updates of a session that only a prompt makes: the harness answering words.
const ANSWERING: [&str; 5] = [
    "agent_message_chunk",
    "agent_thought_chunk",
    "tool_call",
    "tool_call_update",
    "plan",
];

/// A model and thinking level that the harness's last list has; an empty list checks
/// nothing.
pub fn offered(
    label: &str,
    listed: &[Model],
    model: Option<&str>,
    thinking: Option<&str>,
) -> Result<(), Error> {
    let (Some(model), false) = (model, listed.is_empty()) else {
        return Ok(());
    };
    let Some(entry) = listed.iter().find(|entry| entry.model == model) else {
        return Err(Error::refused(
            steery_sdk::refusal::Word::ModelMissing,
            format!("{label} lists no model {model}"),
        ));
    };
    match thinking {
        Some(level) if !entry.thinking.iter().any(|known| known == level) => Err(Error::refused(
            steery_sdk::refusal::Word::SelectionUnsupported,
            format!("{label}'s {model} has no thinking level {level}"),
        )),
        _ => Ok(()),
    }
}

/// Steery's hook command line, as setup wrote it in `file`.
pub fn hook(file: &Path) -> Option<String> {
    std::fs::read_to_string(file)
        .ok()
        .map(|hook| hook.trim().to_owned())
        .filter(|hook| !hook.is_empty())
}

/// `start`: the launch plan of a turn, which runs this driver's binary in its turn mode
/// speaking to `<binary> acp`. The harness resumes a conversation in the folder it ran in
/// (`directory`), so a continue whose folder is gone is refused. Without a `hook`, a
/// permission the harness asks for is rejected. With a `door`, Steery's plugin door, the turn
/// is kept past its words (`Stdin::Held`) and takes every word through that door.
pub fn launch(
    label: &str,
    binary: Option<&Path>,
    start: Start,
    directory: impl FnOnce(&str) -> Result<Option<PathBuf>, Error>,
    hook: Option<String>,
    door: Option<String>,
    steery_config: Option<PathBuf>,
    mcp: Option<PathBuf>,
    gemini_dir: Option<PathBuf>,
    hooks_file: Option<PathBuf>,
    env: BTreeMap<String, String>,
) -> Result<Launch, Error> {
    let binary = binary.ok_or_else(|| {
        Error::refused(
            steery_sdk::refusal::Word::NoBinary,
            format!("{label} is not installed"),
        )
    })?;
    let act = match start.act {
        Act::Continue => "continue",
        Act::Fork => "fork",
        Act::New => "new",
        Act::Hand => {
            return Err(Error::refused(
                steery_sdk::refusal::Word::SelectionUnsupported,
                format!("{label} has no hand-over"),
            ));
        }
    };
    if !start.cwd.is_absolute() || !start.folder.is_absolute() {
        return Err(Error::invalid("the folders must be absolute paths"));
    }
    let id = match start.act {
        Act::New => None,
        _ => {
            let id = start.external_id.clone().ok_or_else(|| {
                Error::invalid(format!("a {act} must name the conversation it acts on"))
            })?;
            let directory = directory(&id)?;
            if start.act == Act::Continue
                && let Some(directory) = directory
                && !directory.is_dir()
            {
                return Err(Error::refused(
                    steery_sdk::refusal::Word::NoPlace,
                    format!(
                        "{} is gone, and {label} resumes the conversation only there",
                        directory.display()
                    ),
                ));
            }
            Some(id)
        }
    };
    let program = std::env::current_exe().map_err(|e| {
        Error::refused(
            steery_sdk::refusal::Word::StartFailed,
            format!("cannot find this driver's own path: {e}"),
        )
    })?;
    let (bare, bare_tools) = match start.bare {
        Some(bare) => {
            std::fs::create_dir_all(&start.folder).map_err(|e| {
                Error::refused(
                    steery_sdk::refusal::Word::StartFailed,
                    format!("cannot create turn folder {}: {e}", start.folder.display()),
                )
            })?;
            let file = start.folder.join("bare-system.txt");
            std::fs::write(&file, &bare.system).map_err(|e| {
                Error::refused(
                    steery_sdk::refusal::Word::StartFailed,
                    format!("cannot write {}: {e}", file.display()),
                )
            })?;
            (Some(file), bare.tools)
        }
        None => (None, BareTools::Shell),
    };
    let door = door
        .map(|url| steery_driver_common::door::strip_url_token(url.trim()))
        .filter(|url| !url.is_empty());
    let held = door.is_some();
    let asked = Asked {
        binary: binary.to_path_buf(),
        act: act.to_owned(),
        id,
        model: start.model,
        thinking: start.thinking,
        inbox: (!held).then(|| start.folder.join("inbox")),
        hook: (bare_tools != BareTools::None).then_some(hook).flatten(),
        door,
        steery_config,
        mcp: bare.is_none().then_some(mcp).flatten(),
        gemini_dir,
        folder: Some(start.folder),
        hooks_file: bare.is_none().then_some(hooks_file).flatten(),
        reads: start.reads,
        bare,
        bare_tools,
    };
    let mut argv = vec![program.to_string_lossy().into_owned(), "turn".to_owned()];
    argv.extend(asked.args());
    Ok(Launch {
        argv,
        env,
        cwd: start.cwd,
        stdin: if held { Stdin::Held } else { Stdin::Words },
        inbox: !held,
    })
}

/// `stop`: the harness has no way to end a turn from outside the process that runs it. A
/// turn of this driver's ends on the runtime's signal, which it passes on as a cancel.
pub fn stop(label: &str, stop: &Stop) -> Result<Stopped, Error> {
    if matches!(stop.holder, Holder::Nobody { .. }) {
        return Ok(Stopped {
            stopped: false,
            proof: Some(format!("no turn runs in {label}")),
        });
    }
    if stop.say.is_some() {
        return Err(Error::refused(
            steery_sdk::refusal::Word::OtherTurn,
            format!("{label}'s driver cannot tell which words began the running turn"),
        ));
    }
    Ok(Stopped {
        stopped: false,
        proof: Some(format!(
            "{label} has no way to end a turn from outside its process"
        )),
    })
}

/// `receipt/find`: whether exactly one of the person's words after the mark (`said`)
/// carries the delivery's marker.
pub fn find(said: &[String], delivery: &str) -> Result<Receipt, Error> {
    let marker = format!("{DELIVERED}{delivery}");
    let found = said.iter().filter(|words| marked(words, &marker)).count();
    Ok(Receipt {
        found: steery_driver_common::receipt::once(found)
            .map_err(steery_driver_common::outcome::unclassified)?,
        owner: None,
    })
}

/// `turn/read`: a line of a turn's output. Standard output is ACP: the session is named
/// by the harness's answer that opens it or by the prompt sent into it, and taken once the
/// harness answers the prompt; its answer to a prompt ends the turn, unless the turn's own
/// line after it says the answer ended it on a failure ([`super::FAILED`]). Standard error
/// is the turn mode's one line, `<refusal word>: <why>`.
pub fn turn_line(label: &str, read: TurnRead) -> TurnLine {
    match read.stream {
        Stream::Stderr => TurnLine {
            refused: read
                .line
                .split_once(':')
                .map(|(word, _)| word.trim())
                .filter(|word| {
                    refusal::ALL.contains(word)
                        || refusal::ONLY_23.contains(word)
                        || matches!(*word, super::SIGNED_OUT | super::LIMITED)
                })
                .map(str::to_owned)
                .or_else(|| (!read.line.trim().is_empty()).then(|| refusal::REFUSED.to_owned())),
            ..TurnLine::default()
        },
        Stream::Stdout => {
            let Ok(line) = serde_json::from_str::<Value>(&read.line) else {
                return TurnLine::default();
            };
            let method = line.get("method").and_then(Value::as_str);
            let answer = method.is_none() && line.get("id").is_some();
            if let Some(model) = runs_on(&line, method) {
                *MODELS
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .of(&read.turn) = Some(model);
            }
            let named = if answer {
                line.pointer("/result/sessionId")
            } else if method == Some("session/prompt") {
                line.pointer("/params/sessionId")
            } else {
                None
            }
            .and_then(Value::as_str)
            .map(str::to_owned);
            let update = (method == Some("session/update"))
                .then(|| line.pointer("/params/update"))
                .flatten();
            let kind = update
                .and_then(|update| update.get("sessionUpdate"))
                .and_then(Value::as_str);
            let failed_line = (!answer && method.is_none())
                .then(|| line.get(super::FAILED).and_then(Value::as_str))
                .flatten();
            let ended = if answer {
                ended(label, &line)
            } else {
                failed_line.map(|error| {
                    steery_driver_common::outcome::ended(TurnState::Failed, Some(error.to_owned()))
                })
            };
            let took = read.delivery.as_ref().and_then(|_| {
                if kind.is_some_and(|kind| ANSWERING.contains(&kind))
                    || ended
                        .as_ref()
                        .is_some_and(|ended| ended.state != TurnState::Failed)
                {
                    Some(true)
                } else {
                    named.is_some().then_some(false)
                }
            });
            let refused = answer
                .then(|| line.get("error"))
                .flatten()
                .map(|error| super::word(error).to_owned())
                .or_else(|| {
                    failed_line
                        .and_then(super::service_refusal)
                        .map(str::to_owned)
                });
            TurnLine {
                named,
                took,
                ended,
                refused,
                events: Vec::new(),
                title: (kind == Some("session_info_update"))
                    .then(|| update?.get("title")?.as_str().map(str::to_owned))
                    .flatten(),
                ..TurnLine::default()
            }
        }
    }
}

/// How the harness's answer ends the turn: a prompt's `stopReason`, or any refusal.
fn ended(label: &str, answer: &Value) -> Option<Ended> {
    if let Some(error) = answer.get("error") {
        return Some(steery_driver_common::outcome::ended(
            TurnState::Failed,
            error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ));
    }
    let reason = answer.pointer("/result/stopReason")?.as_str()?;
    Some(match reason {
        "end_turn" => steery_driver_common::outcome::ended(TurnState::Finished, None),
        "cancelled" => steery_driver_common::outcome::ended(TurnState::Interrupted, None),
        other => steery_driver_common::outcome::ended(
            TurnState::Failed,
            Some(format!("{label} stopped the turn: {other}")),
        ),
    })
}

/// Now, in milliseconds since 1970.
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_line_preserves_signed_out_and_limited_refusals() {
        let stderr = |line: &str| {
            turn_line(
                "Antigravity",
                TurnRead {
                    turn: "t1".into(),
                    stream: Stream::Stderr,
                    line: line.into(),
                    delivery: None,
                },
            )
            .refused
        };
        assert_eq!(
            stderr("signed-out: Antigravity's session/new: Authentication required").as_deref(),
            Some(super::super::SIGNED_OUT)
        );
        assert_eq!(
            stderr("limited: Antigravity's session/prompt: quota exceeded").as_deref(),
            Some(super::super::LIMITED)
        );

        let failed_limit = turn_line(
            "Antigravity",
            TurnRead {
                turn: "t1".into(),
                stream: Stream::Stdout,
                line: r#"{"failed":"API error (attempt 1): Error 429, Message: quota, Status: RESOURCE_EXHAUSTED"}"#.into(),
                delivery: Some("d1".into()),
            },
        );
        assert_eq!(failed_limit.refused.as_deref(), Some(super::super::LIMITED));
        assert_eq!(
            failed_limit.ended.as_ref().map(|e| e.state),
            Some(TurnState::Failed)
        );

        let failed_auth = turn_line(
            "Antigravity",
            TurnRead {
                turn: "t1".into(),
                stream: Stream::Stdout,
                line: r#"{"failed":"API error: Error 401, Status: UNAUTHENTICATED"}"#.into(),
                delivery: Some("d1".into()),
            },
        );
        assert_eq!(
            failed_auth.refused.as_deref(),
            Some(super::super::SIGNED_OUT)
        );
    }

    #[test]
    fn stop_with_nobody_holder_returns_idle_even_when_say_named() {
        let nobody = Stop {
            external_id: "sess-1".into(),
            holder: Holder::Nobody {
                proof: "Antigravity has no live turn".into(),
            },
            say: Some("landing.01a2741c-473b-7c62-b1b1-252570225a58".into()),
        };
        let stopped =
            stop("Antigravity", &nobody).expect("idle session must not be refused with other-turn");
        assert!(!stopped.stopped);

        let running = Stop {
            external_id: "sess-1".into(),
            holder: Holder::Person {
                door: None,
                stop: steery_sdk::wire::harness::HolderStop::Beyond("pid 42".into()),
            },
            say: Some("landing.01a2741c-473b-7c62-b1b1-252570225a58".into()),
        };
        let err = stop("Antigravity", &running).expect_err("running non-door turn refuses");
        assert!(matches!(
            err,
            Error::Refused(ref outcome) if outcome.word == steery_sdk::refusal::Word::OtherTurn
        ));
    }
}
