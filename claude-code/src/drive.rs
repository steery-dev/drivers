//! Claude Code's own way in, from its command line, its registry and its files: who holds a
//! conversation, whether it runs, how a turn starts and stops, how a person reopens it,
//! the models it runs, and its one-shot reader.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;
use steery_driver_common::claude::{self, Settings};
use steery_driver_common::receipt;
use steery_sdk::wire::harness::{
    Act, BareTools, Beyond, Door, Execution, Held, HeldBy, Holder, HolderStop, Launch, Look,
    Looked, Marked, Model, Models, ReadAs, Reader, ReaderPlan, ReaderTools, Receipt, ReceiptFind,
    ReceiptMark, Sample, Sampled, Start, Stdin, Stop, Stopped, Terminal, TerminalCommand,
    TurnState, Unlisted,
};
use steery_sdk::Error;
use steery_sdk::wire::capacity::{AccountKind, Capacity, Identity};
use tokio::sync::Mutex;

use crate::agents;
use crate::registry::{self, Job};
use crate::says::Says;
use crate::transcripts::Store;
use crate::turn::{self, EFFORT, Turn};

/// How a Claude Code session in a terminal holds its conversation, as the line that asks
/// its person to let it be stopped says it.
const IN_A_TERMINAL: &str = "in a terminal";

/// What a person reads of a process holding a conversation that Claude Code's registry
/// does not name: Steery cannot speak to it or stop it.
const UNREACHED: &str = "Claude Code is open where Steery cannot reach it. Quit that Claude Code.";

/// What a terminal into a Claude Code background session says: the session holds the
/// conversation, and attaching to it starts nothing beside it.
const IN_BACKGROUND: &str =
    "A Claude Code background session holds it. The session does not stop when you leave it.";

/// How long one listing of `claude agents` answers `idle` for every conversation asked
/// about meanwhile: a sweep asks for each in turn, and each listing starts the harness.
const LISTING_KEPT: Duration = Duration::from_secs(2);

/// The longest `stop` waits for a background session to be gone after `claude stop`,
/// inside the runtime's bound for it.
const STOP_WITHIN: Duration = Duration::from_millis(2_500);

/// The Claude app takes a Claude Code conversation in at this address and opens it: the
/// one Claude Code's own `/desktop` opens.
fn app_url(id: &str) -> String {
    format!("claude://resume?session={id}")
}

/// Now, in milliseconds since 1970.
fn now() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or_default()
}

/// `held`: the process Claude Code's registry names in the conversation holds it,
/// through the inbox it opens where it opens one, which keeps its own model. Each is
/// stopped exactly: a background session through Claude Code's own `claude stop`, which
/// keeps the conversation and asks nobody (its owner token, while a turn runs; between its
/// turns its owner runs none, and Steery's own words may go in through its inbox); a
/// terminal by the runtime's stop ladder, once its person confirmed that very process.
/// Claude Code opens its transcript only to append to it, so the kernel says nothing
/// between writes, and the registry is what holds it. A process the registry does not
/// name — a session with messaging off, an app with it loaded — that holds or names the
/// transcripts is somewhere this driver cannot speak to or stop, and is never signalled.
pub fn held(root: &Path, store: &Store, held: Held) -> HeldBy {
    let dir = registry::dir(root);
    match registry::live(&dir, &held.external_id) {
        Some(live) => HeldBy::Holder(held_by(
            &held.external_id,
            live,
            steery_driver_common::kernel::started,
        )),
        None => HeldBy::Look(Looked {
            look: Look {
                transcripts: store
                    .transcript(&held.external_id)
                    .map(|file| vec![file])
                    .unwrap_or_default(),
                strays: false,
                beyond: vec![Beyond {
                    arg: None,
                    line: UNREACHED.into(),
                }],
            },
        }),
    }
}

/// [`held`], given the session the registry names in the conversation.
fn held_by(
    external_id: &str,
    live: registry::Live,
    started: impl Fn(u32) -> Option<u64>,
) -> Holder {
    let door = live.socket.is_some().then_some(Door::Keeps);
    let between_turns = live.status.as_deref() == Some("idle");
    let stop = match (u32::try_from(live.pid), live.job) {
        (Ok(pid), Some(job)) => match started(pid).and_then(|start| {
            Job {
                session: external_id.to_owned(),
                job,
                pid,
                start,
            }
            .token()
        }) {
            Some(_) if between_turns => HolderStop::Owner(None),
            Some(token) => HolderStop::Owner(Some(token)),
            // A process whose start cannot be read is one ending.
            None => {
                HolderStop::Beyond("The Claude Code background session ends now. Try again.".into())
            }
        },
        (Ok(pid), None) => match started(pid) {
            Some(process_start) => HolderStop::Process {
                pid,
                process_start,
                certain: true,
                how: IN_A_TERMINAL.into(),
            },
            None => HolderStop::Beyond(format!("Claude Code pid {pid} ends now. Try again.")),
        },
        (Err(_), _) => {
            HolderStop::Beyond("Claude Code runs in a process that Steery cannot identify".into())
        }
    };
    Holder::Person { door, stop }
}

/// `claude agents --json` as last listed, shared by the `idle`s asked meanwhile.
#[derive(Default)]
pub struct Listing {
    last: Mutex<Option<Listed>>,
}

/// One listing: when it was read, when it was asked for (milliseconds since 1970), and
/// what it said.
struct Listed {
    read: Instant,
    asked: u64,
    said: Result<Vec<Value>, String>,
}

impl Listing {
    /// What `claude agents` lists, and when it was asked: one listing at a time, kept
    /// [`LISTING_KEPT`].
    async fn now(&self, binary: &Path) -> (u64, Result<Vec<Value>, String>) {
        let mut last = self.last.lock().await;
        if let Some(listed) = last.as_ref()
            && listed.read.elapsed() < LISTING_KEPT
        {
            return (listed.asked, listed.said.clone());
        }
        let asked = now();
        let said = agents::agents(binary).await;
        *last = Some(Listed {
            read: Instant::now(),
            asked,
            said: said.clone(),
        });
        (asked, said)
    }
}

/// `idle`: what `claude agents` lists and the registry names say of the conversation. A
/// conversation the listing names is what that listing says. One it does not list, whose
/// transcript nobody holds, is a conversation nobody is in (`if_unheld`). Anything else is
/// uncertain, and has no sample. Vacant where it runs nothing and no live session is
/// registered in it — a terminal killed mid-turn leaves exactly that; an idle registered
/// owner is somebody in it: its person may be reading the answer. A background session's
/// run began and ended where its job's timeline says ([`run_times`]); the model and effort
/// are its transcript's newest answer's.
pub async fn idle(root: &Path, store: &Store, listing: &Listing, held: Held) -> Sampled {
    let Some(binary) = crate::binary() else {
        return Sampled { sample: None };
    };
    let (observed_at, listed) = listing.now(&binary).await;
    let Ok(listed) = listed else {
        return Sampled { sample: None };
    };
    let id = &held.external_id;
    let wanted = HashSet::from([id.clone()]);
    let Ok(mut owners) = registry::strict(
        &registry::dir(root),
        &wanted,
        steery_driver_common::kernel::exists,
        steery_driver_common::kernel::started,
    ) else {
        return Sampled { sample: None };
    };
    let Some(mut found) = sample(&listed, id, owners.remove(id).as_ref(), observed_at) else {
        return Sampled { sample: None };
    };
    if let Some(job) = listed_once(&listed, id)
        .and_then(|entry| entry.get("id")?.as_str())
        .filter(|job| plain_job(job))
    {
        (found.started_at, found.ended_at) = run_times(root, job, found.state);
    }
    if let Ok(transcript) = store.transcript(id) {
        let now = store.now(&transcript);
        found.model = now.model;
        found.thinking = now.thinking;
    }
    Sampled {
        sample: Some(found),
    }
}

/// The one row a listing has of conversation `id`.
fn listed_once<'a>(listed: &'a [Value], id: &str) -> Option<&'a Value> {
    let mut rows = listed
        .iter()
        .filter(|entry| entry.get("sessionId").and_then(Value::as_str) == Some(id));
    let first = rows.next()?;
    rows.next().is_none().then_some(first)
}

/// When a background session's latest run began and, where it no longer runs, ended, in
/// milliseconds: the times its job's timeline (`jobs/<job>/timeline.jsonl`, one `{at,
/// state}` row per change) gives the latest stretch of `working` rows and the row after.
fn run_times(root: &Path, job: &str, state: Execution) -> (Option<u64>, Option<u64>) {
    let Ok(timeline) = std::fs::read(root.join("jobs").join(job).join("timeline.jsonl")) else {
        return (None, None);
    };
    let rows: Vec<(u64, bool)> = timeline
        .split(|byte| *byte == b'\n')
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter_map(|row| {
            let at = crate::events::millis(row.get("at")?.as_str()?)?;
            Some((at, row.get("state")?.as_str()? == "working"))
        })
        .collect();
    let Some(last_working) = rows.iter().rposition(|(_, working)| *working) else {
        return (None, None);
    };
    let began = rows[..=last_working]
        .iter()
        .rev()
        .take_while(|(_, working)| *working)
        .last()
        .map(|(at, _)| *at);
    let ended = (state != Execution::Running)
        .then(|| rows.get(last_working + 1))
        .flatten()
        .map(|(at, _)| *at);
    (began, ended)
}

/// What a listing asked for at `observed_at` and the session the registry names say of
/// `id`: first as it stands whoever holds its transcript, then as it stands only where
/// nobody does. A turn that stopped on an error of Claude Code's own failed, in its words.
fn sample(
    listed: &[Value],
    id: &str,
    owner: Option<&registry::Strict>,
    observed_at: u64,
) -> Option<Sample> {
    let (running, if_unheld) = match agents::execution(listed, id, owner, false) {
        Some(running) => (running, false),
        None => (agents::execution(listed, id, owner, true)?, true),
    };
    let failed = (!running)
        .then(|| listed_once(listed, id).and_then(agents::end))
        .flatten()
        .filter(|ended| ended.state == TurnState::Failed);
    Some(Sample {
        state: match (running, &failed) {
            (true, _) => Execution::Running,
            (false, Some(_)) => Execution::Failed,
            (false, None) => Execution::Finished,
        },
        observed_at,
        started_at: None,
        ended_at: None,
        model: None,
        thinking: None,
        error: failed.and_then(|ended| ended.error),
        account: None,
        vendor_model: None,
        vacant: !running && owner.is_none(),
        if_unheld,
    })
}

/// `stop`: a background session's own `claude stop <job>`, which keeps the conversation,
/// then its registry entry and `claude agents` watched until it is gone, inside the
/// runtime's bound for a stop. `claude stop` leaves the commands the session was running
/// in groups of their own (its tools' shells, run in the background or not) running
/// with nobody to read them, so what the session's process had started as the stop began
/// is ended once it is gone ([`end_left`]). A session in a terminal has no graceful stop
/// of Claude Code's own: the runtime's signals end it. A stop naming a say ends the
/// session only where the turn running took that say's words ([`said_turn`]), and
/// refuses where only signals could end it: none follow it.
pub async fn stop(root: &Path, store: &Store, says: &Says, stop: Stop) -> Result<Stopped, Error> {
    if let Some(say) = stop.say.as_deref()
        && let Some(stopped) = said_turn(root, store, says, &stop.external_id, say)?
    {
        return Ok(stopped);
    }
    let token = match stop.holder {
        // An owner that ran no turn as `held` read it is the background session in it now,
        // which a turn may have begun in since, and which a stop still ends.
        Holder::Person {
            stop: HolderStop::Owner(token),
            ..
        } => match token.or_else(|| {
            registry::job(&registry::dir(root), &stop.external_id).and_then(|job| job.token())
        }) {
            Some(token) => token,
            None => {
                return Ok(Stopped {
                    stopped: false,
                    proof: Some("no Claude Code background session holds it now".into()),
                });
            }
        },
        _ if stop.say.is_some() => {
            return Err(Error::refused(steery_sdk::refusal::Word::NotStopped, "Claude Code outside a background session has no stop of its own for one turn"));
        }
        Holder::Person {
            stop: HolderStop::Process { pid, .. },
            ..
        } => {
            return Ok(Stopped {
                stopped: false,
                proof: Some(format!(
                    "Claude Code in a terminal (pid {pid}) has no stop of its own. Steery signals \
                     it."
                )),
            });
        }
        _ => {
            return Ok(Stopped {
                stopped: false,
                proof: None,
            });
        }
    };
    let job = Job::of(&token)
        .filter(|job| job.session == stop.external_id)
        .ok_or_else(|| {
            Error::invalid("the owner token names no background session of this conversation")
        })?;
    let deadline = tokio::time::Instant::now() + STOP_WITHIN;
    let dir = registry::dir(root);
    let refused = |line: String| Error::refused(steery_sdk::refusal::Word::NotStopped, line);
    let Some(before) = registry::strict_one(&dir, &job.session).map_err(refused)? else {
        return Ok(Stopped {
            stopped: false,
            proof: Some(format!(
                "background session {} is no longer registered",
                job.job
            )),
        });
    };
    if before.pid != job.pid
        || before.start.abs_diff(job.start) > steery_sdk::wire::process::SAME_START_MS
        || before.kind.as_deref() != Some("bg")
        || before.job.as_deref() != Some(&job.job)
    {
        return Ok(Stopped {
            stopped: false,
            proof: Some(format!(
                "background session {} no longer holds {}",
                job.job, job.session
            )),
        });
    }
    let binary = crate::binary()
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "claude is not installed here"))?;
    let left = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let running = steery_driver_common::kernel::descendants(job.pid);
    agents::stop(&binary, &job.job, left())
        .await
        .map_err(refused)?;
    loop {
        let registered = registry::strict_one(&dir, &job.session).map_err(refused)?;
        let listed = tokio::time::timeout(left(), agents::agents(&binary))
            .await
            .map_err(|_| refused("the background session still runs after `claude stop`".into()))?
            .map_err(refused)?;
        if registered.is_none() && !agents::active(&listed, &job.session) {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(refused(
                "the background session still runs after `claude stop`".into(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ended = end_left(&running, deadline).await;
    Ok(Stopped {
        stopped: true,
        proof: Some(format!(
            "`claude stop {}` ended background session pid {} in {}{ended}",
            job.job, job.pid, job.session
        )),
    })
}

/// How long the commands a stopped session left running have to end on SIGTERM before
/// SIGKILL.
pub(crate) const COMMANDS_END_WITHIN: Duration = Duration::from_millis(500);

/// End what a stopped session's process had started and that outlived it: SIGTERM, then
/// SIGKILL for whatever is still there after [`COMMANDS_END_WITHIN`] or by `deadline`,
/// each to the process read then alone and the group it leads. What the proof says of it.
pub(crate) async fn end_left(running: &[(u32, u64)], deadline: tokio::time::Instant) -> String {
    let termed = steery_driver_common::kernel::signal(running, libc::SIGTERM);
    if termed == 0 {
        return String::new();
    }
    let killed_by = (tokio::time::Instant::now() + COMMANDS_END_WITHIN)
        .min(deadline - Duration::from_millis(100));
    while tokio::time::Instant::now() < killed_by {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if running
            .iter()
            .all(|&(pid, start)| steery_driver_common::kernel::started(pid) != Some(start))
        {
            return format!(", and the {termed} processes it left running ended on SIGTERM");
        }
    }
    let killed = steery_driver_common::kernel::signal(running, libc::SIGKILL);
    format!(", and of the {termed} processes that it left running, {killed} got SIGKILL")
}

/// Whether the turn running in `external_id` took the words of say `say` (PROTOCOL.md
/// §4.2), its transcript read on first: none where it does, `stopped` false where no turn
/// runs, and refused `other-turn` where another runs or Claude Code says nothing of one.
/// Words that went in before the transcript's newest turn end were a turn's that is over.
fn said_turn(
    root: &Path,
    store: &Store,
    says: &Says,
    external_id: &str,
    say: &str,
) -> Result<Option<Stopped>, Error> {
    let other = |line: &str| Err(Error::refused(steery_sdk::refusal::Word::OtherTurn, line));
    let Some(live) = registry::live(&registry::dir(root), external_id) else {
        return Ok(Some(Stopped {
            stopped: false,
            proof: Some("no Claude Code session holds it now".into()),
        }));
    };
    match live.status.as_deref() {
        Some("busy" | "waiting") => {}
        Some(status) => {
            return Ok(Some(Stopped {
                stopped: false,
                proof: Some(format!("the Claude Code session in it is {status}")),
            }));
        }
        None => return other("the Claude Code session in it says nothing about a turn"),
    }
    let transcript = store.transcript(external_id).ok();
    says.read(external_id, transcript.as_deref());
    let ended = transcript.as_deref().and_then(|path| store.now(path).ended);
    if says
        .took(external_id)
        .iter()
        .any(|(id, went)| id == say && ended.is_none_or(|ended| *went > ended))
    {
        Ok(None)
    } else if says.waits(external_id, say) {
        other(
            "its words still wait in Claude Code's inbox. The turn that runs is a different turn.",
        )
    } else {
        other("the turn that runs in Claude Code did not take its words")
    }
}

pub fn mark(root: &Path, store: &Store, mark: ReceiptMark) -> Result<Marked, Error> {
    let path = store.transcript_for_receipt(&mark.external_id)?;
    let owner = registry::job(&registry::dir(root), &mark.external_id).and_then(|job| job.token());
    receipt::mark_file(path, owner)
}

pub fn find(store: &Store, find: ReceiptFind) -> Result<Receipt, Error> {
    receipt::find_file(
        &store.transcript_for_receipt(&find.external_id)?,
        &find,
        input_carries,
    )
}

/// Whether a record is a person's input whose text carries `marker` whole. Words sent
/// through a live session's inbox arrive as another session's message: `isMeta`, with a
/// `peer` origin. They are the input all the same. Sent while a turn runs, they arrive as
/// a queued prompt instead ([`crate::events::queued`]), and no `user` record repeats them.
pub(crate) fn input_carries(record: &Value, marker: &str) -> bool {
    if let Some(queued) = crate::events::queued(record) {
        return matches!(
            queued.pointer("/origin/kind").and_then(Value::as_str),
            Some("human" | "peer")
        ) && carries(queued.get("prompt"), marker);
    }
    let input = record.get("type").and_then(Value::as_str) == Some("user")
        && (record.get("isMeta").and_then(Value::as_bool) != Some(true)
            || record.pointer("/origin/kind").and_then(Value::as_str) == Some("peer"))
        && record.get("isSidechain").and_then(Value::as_bool) != Some(true)
        && record.get("isSynthetic").and_then(Value::as_bool) != Some(true);
    let Some(message) = record.get("message").filter(|_| input) else {
        return false;
    };
    message.get("role").and_then(Value::as_str) == Some("user")
        && carries(message.get("content"), marker)
}

/// Whether a message's content, its text or any of its text parts, carries `marker` whole.
fn carries(content: Option<&Value>, marker: &str) -> bool {
    match content {
        Some(Value::String(text)) => receipt::marked(text, marker),
        Some(Value::Array(parts)) => parts.iter().any(|part| {
            part.get("type").and_then(Value::as_str) == Some("text")
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| receipt::marked(text, marker))
        }),
        _ => false,
    }
}

/// Claude Code's model aliases, as its model configuration documents them
/// (https://code.claude.com/docs/en/model-config, "Model aliases"), each with what a person
/// reads and the model families it runs: an alias resolves to the newest model of its
/// family the account's provider serves, so the list never goes stale with a release.
/// `opus` first: it is what `default` resolves to on every account type the page names
/// ("Default model setting"). `default` itself is left out: it names no model. A fresh
/// Claude Code names none in its settings, so listing only that left a person Default alone
/// (Ali's first run, #product Slack thread 2026-10-19).
const ALIASES: [(&str, &str, &[&str]); 8] = [
    ("opus", "Opus", &["opus"]),
    ("sonnet", "Sonnet", &["sonnet"]),
    ("haiku", "Haiku", &["haiku"]),
    ("fable", "Fable", &["fable"]),
    (
        "best",
        "Best: Fable where it runs, else Opus",
        &["fable", "opus"],
    ),
    (
        "opusplan",
        "Opus to plan, Sonnet to work",
        &["opus", "sonnet"],
    ),
    ("opus[1m]", "Opus, 1M context", &["opus"]),
    ("sonnet[1m]", "Sonnet, 1M context", &["sonnet"]),
];

/// The models Claude Code lets run here (`availableModels`,
/// https://code.claude.com/docs/en/model-config, "Merge behavior"): a managed file's list
/// where one sets it, the last that does winning, which nothing else extends; else the user
/// settings' own (`<root>/settings.json`). Project and local settings only add to that list,
/// for their own folder, so a list for the whole machine leaves them out. None where no file
/// restricts them. A value that is not a list allows none but Claude Code's default, as
/// Claude Code enforces it.
fn allowed(managed: &[PathBuf], root: &Path) -> Option<Vec<String>> {
    let listed = |file: &Path| -> Option<Vec<String>> {
        let value: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        let listed = value.get("availableModels")?;
        Some(
            listed
                .as_array()
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        )
    };
    managed
        .iter()
        .filter_map(|file| listed(file))
        .next_back()
        .or_else(|| listed(&root.join("settings.json")))
}

/// Whether the allowlist (`availableModels`, [`allowed`]) lets `model` run, by the page's
/// rules ("Restrict model selection", "Merge behavior"): every model where none is set. An
/// entry is a family (`sonnet`), a version prefix (`claude-sonnet-4-5`, also allowing later
/// ids that extend it) or a full id; an entry naming a version of a family turns that
/// family's own entry off. An alias runs where every family it may run is allowed: Claude
/// Code then runs the newest version allowed, and `best` with Fable blocked is no Fable.
fn allows(allowed: Option<&[String]>, model: &str) -> bool {
    let Some(allowed) = allowed else {
        return true;
    };
    let model = model.strip_suffix("[1m]").unwrap_or(model);
    let versioned = |family: &str| -> String { format!("claude-{family}") };
    if let Some((.., families)) = ALIASES.iter().find(|(alias, ..)| *alias == model) {
        return families.iter().all(|family| {
            allowed
                .iter()
                .any(|entry| entry == family || entry.starts_with(&versioned(family)))
        });
    }
    allowed.iter().any(|entry| {
        if entry.contains('-') {
            model == entry || model.starts_with(&format!("{entry}-"))
        } else {
            model.starts_with(&versioned(entry))
                && !allowed
                    .iter()
                    .any(|other| other.starts_with(&versioned(entry)))
        }
    })
}

/// What `claude auth status --json` says: an object that holds a boolean `loggedIn`. None
/// where Claude Code is not here, or it gave no such answer: it did not start, did not end
/// within [`steery_driver_common::program::PROBE`] (it is killed then), or printed no
/// `loggedIn` whatever its exit. Why is written to standard error, the program's log the
/// runtime keeps: `Models` has no field for a reason (PROTOCOL.md §4.2), so a person sees
/// none. `claude auth status --help`: "Show authentication status". It writes nothing a
/// login does not also write. An `ANTHROPIC_API_KEY` in the driver's environment counts:
/// `"loggedIn": true, "authMethod": "api_key"` (Claude Code 2.1.310); `key: false` asks
/// with that variable taken away, so it says whether Claude Code is signed in by itself.
pub(crate) async fn auth_status(key: bool) -> Option<Value> {
    if in_bundle() {
        return Some(bundle_status(bundle_credentials_json().as_ref()));
    }
    let binary = crate::binary()?;
    let mut command = steery_driver_common::program::helper(&binary);
    command.args(["auth", "status", "--json"]);
    if !key {
        command.env_remove(steery_driver_common::anthropic::VARIABLE);
    }
    let answer = match steery_driver_common::program::ask(command).await {
        Ok(answer) => answer,
        Err(why) => {
            eprintln!("claude auth status: {why}, so nothing is claimed of its sign-in");
            return None;
        }
    };
    let said = serde_json::from_slice::<Value>(&answer.stdout)
        .ok()
        .filter(|status| status.get("loggedIn").is_some_and(Value::is_boolean));
    if said.is_none() {
        eprintln!(
            "claude auth status: exit {}, no `loggedIn` in its output",
            answer
                .code
                .map_or("by signal".to_owned(), |code| code.to_string())
        );
    }
    said
}

/// Whether Claude Code is logged in here, as `claude auth status --json` says it: its
/// `loggedIn` ([`auth_status`]).
pub(crate) async fn signed_in(key: bool) -> Option<bool> {
    auth_status(key).await?.get("loggedIn")?.as_bool()
}

/// `models`: Claude Code names no models on its command line. It lists its documented
/// aliases ([`ALIASES`]), the one this machine chose in its own settings (`model` in
/// `settings.json`) first, each with the effort levels it takes ([`turn::efforts`]), any
/// other model it runs taking every level; only those its `availableModels` allow
/// ([`allowed`]). It says whether Claude Code is logged in ([`signed_in`]), so a login made
/// in a terminal lifts a sign-in failure on its own (Ali's first run, #product Slack thread
/// 2026-10-19), and watches the files a login, a model choice and a policy change rewrite.
/// Signed in, under the protocol `picked` 18 or newer, it also says when ([`signed_in_at`]):
/// a login while `claude auth status` said yes all along (a revoked token) lifts it too.
/// Each alias also says the families it runs ([`ALIASES`]), so the server reads `opusplan` as
/// no Opus and `opus[1m]` as the same Opus as `opus`, and each model whose road Claude Code
/// reaches it by ([`claude::Road::access`]); `serve` drops either from a pick that lacks it.
pub async fn models(home: &Path, root: &Path) -> Models {
    let (models, watch, _) = catalog(home, root);
    let signed_in = signed_in(true).await;
    let signed_in_at = match signed_in == Some(true) {
        true => signed_in_at(root).await,
        false => None,
    };
    Models {
        models,
        unlisted: Some(Unlisted {
            thinking: EFFORT.map(String::from).to_vec(),
        }),
        watch,
        signed_in,
        signed_in_at,
    }
}

/// The vendor of every model Claude Code runs.
pub const VENDOR: &str = "anthropic";

/// The vendor's id of the model Claude Code spells `model`: itself where it is one
/// (`claude-opus-5-5`, its one-million-token window `[1m]` aside), none for an alias (`opus`).
pub fn vendor_model(model: &str) -> Option<String> {
    let concrete = model.strip_suffix("[1m]").unwrap_or(model);
    concrete.starts_with("claude-").then(|| concrete.to_owned())
}

/// What [`models`] lists here ([`listed`]), each with whose road Claude Code reaches it by
/// ([`claude::Road::access`]), the files a login, a model choice and a policy change rewrite, and
/// the variables its turns get ([`Settings`]), none where a settings file is unreadable.
fn catalog(home: &Path, root: &Path) -> (Vec<Model>, Vec<PathBuf>, Option<Settings>) {
    let managed = claude::managed_files();
    let mut models = listed(root, &managed);
    let settings = Settings::read(root, &managed);
    let access = settings.as_ref().and_then(|settings| settings.road().access());
    for model in &mut models {
        model.access = access;
    }
    let mut watch = vec![
        root.join("settings.json"),
        crate::state_file(home, root),
        // Where Claude Code keeps a login's credentials outside a keychain.
        root.join(".credentials.json"),
    ];
    watch.extend(managed);
    (models, watch, settings)
}

/// `capacity` (protocol 26): the models of [`models`], each Anthropic's, with the vendor's id
/// only where the model is one (`claude-opus-5-5`, not the alias `opus`, which resolves to
/// the newest of its family; an alias's families are no vendor ids, so it says no `runs`).
/// One identity: the account `claude auth status --json` names by its `orgId` (an
/// organization), signed in as it says. Claude Code counts nothing here, so the identity has
/// no bucket: its allowance reads `unknown`, never `ok`. A limit it hits is the `limited`
/// outcome of the turn. Each model says whether Claude Code reaches its road's endpoint
/// ([`claude::Road::endpoint`]) through the proxy its settings name, probed while `claude auth
/// status` runs.
pub async fn capacity(home: &Path, root: &Path) -> Result<Capacity, Error> {
    if crate::binary().is_none() {
        return Err(Error::refused(
            steery_sdk::refusal::Word::NoBinary,
            "claude is not installed here",
        ));
    }
    let (models, watch, settings) = catalog(home, root);
    let endpoint = settings.as_ref().and_then(|settings| settings.road().endpoint());
    let proxies = settings.as_ref().map(Settings::proxies).unwrap_or_default();
    let (status, reach) = tokio::join!(
        crate::quota::status(),
        steery_driver_common::reach::at(endpoint, &proxies)
    );
    let said = status
        .as_ref()
        .and_then(|status| status.get("loggedIn")?.as_bool());
    let signed_in_at = match said {
        Some(true) => signed_in_at(root).await,
        _ => None,
    };
    let account = status
        .as_ref()
        .and_then(|status| status.get("orgId")?.as_str())
        .and_then(|id| steery_driver_common::capacity::account(VENDOR, &[(id, AccountKind::Org)]));
    Ok(Capacity {
        models: models
            .into_iter()
            .map(|mut model| {
                let vendor_model = vendor_model(&model.model);
                model.runs.clear();
                steery_driver_common::capacity::model(
                    model,
                    Some(VENDOR.into()),
                    vendor_model,
                    reach.clone(),
                )
            })
            .collect(),
        identities: vec![Identity {
            vendor: VENDOR.into(),
            account,
            signed_in: steery_driver_common::capacity::signed_in(said),
            signed_in_at,
            buckets: Vec::new(),
        }],
        watch,
    })
}

/// When Claude Code last wrote its login's credentials here: the later of `.credentials.json`
/// in its configuration folder `root` changing and, on macOS, its keychain item's
/// ([`keychain_service`]) `mdat`. None where neither is here.
async fn signed_in_at(root: &Path) -> Option<u64> {
    use steery_driver_common::credentials;
    let file = credentials::file_written(&root.join(".credentials.json"));
    if in_bundle() {
        return file;
    }
    let keychain = credentials::keychain_written(&keychain_service(), None).await;
    file.max(keychain)
}

/// The keychain service Claude Code keeps a login's credentials under, before the suffix
/// [`keychain_service`] adds.
const KEYCHAIN: &str = "Claude Code-credentials";

/// The service Claude Code (2.1.325, its bundle's `N3`) names its keychain item: [`KEYCHAIN`],
/// and where `CLAUDE_SECURESTORAGE_CONFIG_DIR`, else `CLAUDE_CONFIG_DIR`, names a folder, `-`
/// and the first 8 hex digits of that name's SHA-256. Claude Code hashes the name in Unicode
/// NFC: a folder named otherwise finds no item here.
fn keychain_service() -> String {
    let folder = std::env::var_os("CLAUDE_SECURESTORAGE_CONFIG_DIR")
        .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR"))
        .unwrap_or_default();
    service_for(&folder)
}

fn service_for(folder: &std::ffi::OsStr) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut service = KEYCHAIN.to_owned();
    if !folder.is_empty() {
        service.push('-');
        for byte in &Sha256::digest(folder.as_encoded_bytes())[..4] {
            let _ = write!(service, "{byte:02x}");
        }
    }
    service
}

fn in_bundle() -> bool {
    std::env::var_os("STEERY_CLAUDE_BUNDLE").is_some()
}

// Login writes both files in the same private directory. A missing file never authorizes
// a query against a different login or an interactive Keychain read.
fn bundle_credentials_json() -> Option<(PathBuf, Value)> {
    let root = PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR")?);
    if !root.is_absolute() {
        return None;
    }
    let bytes = std::fs::read(root.join(".credentials.json")).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc["claudeAiOauth"].is_object().then_some((root, doc))
}

fn bundle_status(credentials: Option<&(PathBuf, Value)>) -> Value {
    let Some((root, doc)) = credentials else {
        return serde_json::json!({"loggedIn": false});
    };
    let oauth = &doc["claudeAiOauth"];
    let config = std::fs::read(root.join(".claude.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .unwrap_or_default();
    let account = &config["oauthAccount"];
    serde_json::json!({
        "loggedIn": oauth["accessToken"].as_str().is_some_and(|s| !s.is_empty()),
        "email": account["emailAddress"],
        "orgName": account["organizationName"],
        "orgId": oauth["organizationUuid"].as_str().or_else(|| account["organizationUuid"].as_str()),
        "subscriptionType": oauth["subscriptionType"]
    })
}

pub(crate) async fn bundle_probe() -> steery_driver_common::bundle_probe::BundleProbe {
    use steery_driver_common::bundle_probe::{claude_usage, parse_claude_auth_status, parse_claude_credentials};

    let credentials = bundle_credentials_json();
    let mut probe = parse_claude_auth_status(&bundle_status(credentials.as_ref()));
    if let Some((_, doc)) = credentials
        && let Some((token, plan)) = parse_claude_credentials(&doc)
    {
        probe.plan = plan;
        claude_usage(&mut probe, &token).await;
    }
    probe
}

pub(crate) async fn bundle_refresh() -> Result<(), (u8, String)> {
    use steery_driver_common::bundle_probe::{
        REFRESH_EXIT_PERMANENT, REFRESH_EXIT_TRANSIENT, RefreshOutcome, refresh_claude_credentials,
        write_json_0600,
    };

    let Some((root, doc)) = bundle_credentials_json() else {
        return Err((
            REFRESH_EXIT_PERMANENT,
            "Claude Code bundle has no credentials to refresh. Sign in again on Mac.".into(),
        ));
    };
    match refresh_claude_credentials(&doc).await {
        RefreshOutcome::Refreshed(updated) => {
            write_json_0600(&root.join(".credentials.json"), &updated)
                .map_err(|err| (REFRESH_EXIT_TRANSIENT, format!("writing refreshed credentials: {err}")))
        }
        RefreshOutcome::Permanent(why) => Err((REFRESH_EXIT_PERMANENT, why)),
        RefreshOutcome::Transient(why) => Err((REFRESH_EXIT_TRANSIENT, why)),
    }
}

/// The ids of the models [`models`] lists, in the configuration folder `root`: each one
/// spends the account that Claude Code is signed in to.
pub(crate) fn model_ids(root: &Path) -> Vec<String> {
    listed(root, &claude::managed_files())
        .into_iter()
        .map(|model| model.model)
        .collect()
}

/// The models [`models`] lists, read from the configuration folder `root` and the
/// `managed` settings files. An alias says the families it runs; a chosen concrete id
/// (`claude-opus-5-5`) runs itself.
fn listed(root: &Path, managed: &[PathBuf]) -> Vec<Model> {
    let thinking = |model: &str| -> Vec<String> {
        turn::efforts(model)
            .iter()
            .map(|&level| level.to_owned())
            .collect()
    };
    let chosen = std::fs::read(root.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| value.get("model")?.as_str().map(str::to_owned))
        .filter(|model| !model.is_empty() && model != "default");
    let allowed = allowed(managed, root);
    let mut models: Vec<Model> = ALIASES
        .iter()
        .map(|(alias, label, families)| Model {
            provider: None,
            model: (*alias).to_owned(),
            label: Some((*label).to_owned()),
            thinking: thinking(alias),
            cost: None,
            runs: families.iter().map(|&family| family.to_owned()).collect(),
            access: None,
        })
        .collect();
    if let Some(chosen) = chosen {
        let first = match models.iter().position(|model| model.model == chosen) {
            Some(at) => models.remove(at),
            None => Model {
                provider: None,
                thinking: thinking(&chosen),
                model: chosen,
                label: None,
                cost: None,
                runs: Vec::new(),
                access: None,
            },
        };
        models.insert(0, first);
    }
    models.retain(|model| allows(allowed.as_deref(), &model.model));
    models
}

/// Validate `model` against `availableModels` in managed settings and the active
/// `CLAUDE_CONFIG_DIR` / `~/.claude` `root`. Evaluated post-mount inside the turn wrapper
/// so workspace Model Pool bundles are checked against their own overlay settings rather than
/// the host machine's `~/.claude/settings.json`.
pub(crate) fn validate_model(root: &Path, model: Option<&str>) -> Result<(), String> {
    let Some(model) = model else {
        return Ok(());
    };
    if model.trim().is_empty()
        || !allows(allowed(&claude::managed_files(), root).as_deref(), model)
    {
        return Err(format!(
            "{}: Claude Code does not run {model} here",
            steery_sdk::refusal::MODEL_MISSING
        ));
    }
    Ok(())
}

/// `start`: the plan of a turn this driver's own binary runs in its turn mode
/// ([`turn`]), the words on standard input. A continue or a fork names a conversation
/// Claude Code has here; an effort is one of Claude's own levels; `availableModels`
/// restriction is validated post-mount inside the turn wrapper against the active
/// `CLAUDE_CONFIG_DIR` so workspace Model Pool bundle overlays run cleanly on hosts with
/// different personal model allowlists.
pub fn start(store: &Store, config: &Path, start: Start) -> Result<Launch, Error> {
    let binary = crate::binary()
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "claude is not installed here"))?;
    match (start.act, start.external_id.as_deref()) {
        (Act::Continue | Act::Fork, Some(id)) => {
            store.session(id)?;
        }
        (Act::Continue | Act::Fork, None) => {
            return Err(Error::invalid(
                "a continue or a fork must name its conversation",
            ));
        }
        (Act::New, _) => {}
        (Act::Hand, _) => {
            return Err(Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, "Claude Code does not run a hand over as a turn"));
        }
    }
    if let Some(thinking) = &start.thinking
        && !EFFORT.contains(&thinking.as_str())
    {
        return Err(Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, format!("Claude Code does not take the effort {thinking}")));
    }
    if let Some(model) = &start.model
        && model.trim().is_empty()
    {
        return Err(Error::refused(steery_sdk::refusal::Word::ModelMissing, format!("Claude Code does not run {model} here")));
    }
    let me = std::env::current_exe().map_err(|e| {
        Error::refused(steery_sdk::refusal::Word::StartFailed, format!("cannot find this driver: {e}"))
    })?;
    let bare_tools = start
        .bare
        .as_ref()
        .map_or(BareTools::Shell, |bare| bare.tools);
    let door_url = std::env::var("STEERY_DOOR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::fs::read_to_string(crate::setup::door_file(config)).ok())
        .map(|v| steery_driver_common::door::strip_url_token(v.trim()))
        .filter(|v| !v.is_empty());
    let (bare, bare_file, door, stdin) = match (start.bare, door_url) {
        (Some(bare), Some(url)) => {
            let file = start.folder.join("bare-system.txt");
            if let Some(parent) = file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(&file, &bare.system).map_err(|e| {
                Error::refused(
                    steery_sdk::refusal::Word::StartFailed,
                    format!("cannot write bare system prompt {}: {e}", file.display()),
                )
            })?;
            (None, Some(file), Some(url), Stdin::Held)
        }
        (None, Some(url)) => (None, None, Some(url), Stdin::Held),
        (Some(bare), None) => (Some(bare.system), None, None, Stdin::Words),
        (None, None) => (None, None, None, Stdin::Words),
    };
    let mut argv = vec![
        me.to_str()
            .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::StartFailed, "this driver's path is not text"))?
            .to_owned(),
        turn::MODE.to_owned(),
    ];
    argv.extend(
        Turn {
            binary,
            act: start.act,
            id: start.external_id,
            worktree: start.worktree,
            model: start.model,
            thinking: start.thinking,
            reads: start.reads,
            bare,
            bare_file,
            bare_tools,
            door,
            steery_config: Some(config.to_owned()),
            folder: Some(start.folder),
        }
        .args()
        .map_err(|why| Error::refused(steery_sdk::refusal::Word::StartFailed, why))?,
    );
    Ok(Launch {
        argv,
        env: BTreeMap::new(),
        cwd: start.cwd,
        stdin,
        inbox: false,
    })
}

/// `terminal`: `cd '<cwd>' && claude --resume <id>`, or `claude attach <job>` while a
/// background session holds it, with `CLAUDE_CONFIG_DIR='<root>'` before claude where
/// the conversation is filed under another configuration than Claude Code's default. A
/// conversation the Claude app started opens there too.
pub fn terminal(home: &Path, store: &Store, terminal: Terminal) -> Result<TerminalCommand, Error> {
    let id = &terminal.external_id;
    let unknown = || {
        Error::refused(steery_sdk::refusal::Word::Gone, format!("Claude Code has no conversation {id} here"))
    };
    if !uuid(id) {
        return Err(unknown());
    }
    let session = store.session(id)?;
    let filed = session.transcripts.first().ok_or_else(unknown)?;
    let root = config_root(filed).ok_or_else(unknown)?;
    if !terminal.cwd.is_absolute() {
        return Err(Error::invalid("the folder is not an absolute path"));
    }
    let cwd = terminal
        .cwd
        .to_str()
        .ok_or_else(|| Error::invalid("the folder is not text"))?;
    let mut command = format!("cd {} && ", quoted(cwd));
    if root != claude::default_root(home) {
        let root = root
            .to_str()
            .ok_or_else(|| Error::invalid("Claude Code's configuration folder is not text"))?;
        command.push_str(&format!("CLAUDE_CONFIG_DIR={} ", quoted(root)));
    }
    let (args, line) = match &terminal.holder {
        Some(Holder::Person {
            stop: HolderStop::Owner(token),
            ..
        }) => {
            // Between its turns, the background session in it now.
            let job = match token {
                Some(token) => Job::of(token),
                None => registry::job(&registry::dir(root), id),
            };
            match job.filter(|job| plain_job(&job.job)) {
                Some(job) => (
                    format!("attach {}", job.job),
                    Some(IN_BACKGROUND.to_owned()),
                ),
                None if token.is_some() => {
                    return Err(Error::invalid(
                        "the owner token names no background session",
                    ));
                }
                // Gone since: nobody holds it.
                None => (format!("--resume {id}"), None),
            }
        }
        Some(Holder::Person {
            stop: HolderStop::Process { pid, .. },
            ..
        }) => (
            format!("--resume {id}"),
            Some(format!(
                "Claude Code has it open already (pid {pid}). This command opens a second session \
                 on it."
            )),
        ),
        Some(Holder::Person {
            stop: HolderStop::Beyond(how),
            ..
        }) => (format!("--resume {id}"), Some(how.clone())),
        _ => (format!("--resume {id}"), None),
    };
    command.push_str(&format!("claude {args}"));
    Ok(TerminalCommand {
        command,
        app: session.app.then(|| app_url(id)),
        line,
    })
}

/// The configuration root a transcript is filed under: `<root>/projects/<folder>/<id>.jsonl`.
fn config_root(transcript: &Path) -> Option<&Path> {
    let projects = transcript.parent()?.parent()?;
    (projects.file_name()? == "projects").then_some(())?;
    projects.parent()
}

/// Whether an id is a UUID as Claude Code names its conversations.
fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// Whether a background session's short id is one plain word.
fn plain_job(job: &str) -> bool {
    !job.is_empty()
        && !job.starts_with('-')
        && job
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// One literal POSIX shell word.
pub(crate) fn quoted(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// `reader`: `claude --print`, the words on standard input, on the model given, else the
/// one this machine chose in Claude Code's settings, at the `--effort` given, with nothing
/// of the machine's own: `--tools ""` disables every built-in tool (or `Read,Glob,Grep`
/// for a reader that looks, with `--permission-prompts none` refusing whatever would stop
/// to ask), `--strict-mcp-config` with an empty `--mcp-config` leaves no MCP server to reach,
/// `--safe-mode` drops memory files, skills, plugins, hooks — Steery's own among them,
/// so the run is never seen as a conversation — commands and agents, and
/// `--no-session-persistence` leaves nothing behind. The answer is the whole output.
pub fn reader(reader: Reader) -> Result<ReaderPlan, Error> {
    let binary = crate::binary()
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "claude is not installed here"))?;
    if !reader.cwd.is_absolute() {
        return Err(Error::invalid(
            "the reader's folder is not an absolute path",
        ));
    }
    if let Some(thinking) = &reader.thinking
        && !EFFORT.contains(&thinking.as_str())
    {
        return Err(Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, format!("Claude Code does not take the effort {thinking}")));
    }
    let mut argv: Vec<String> = vec![
        binary
            .to_str()
            .ok_or_else(|| Error::invalid("claude's path is not text"))?
            .to_owned(),
        "--print".into(),
        "--output-format".into(),
        "text".into(),
    ];
    if let Some(model) = reader.model {
        argv.extend(["--model".into(), model]);
    }
    if let Some(thinking) = reader.thinking {
        argv.extend(["--effort".into(), thinking]);
    }
    if let Some(system) = reader.system {
        argv.extend(["--system-prompt".into(), system]);
    }
    match reader.tools {
        ReaderTools::None => argv.extend(["--tools".into(), String::new()]),
        ReaderTools::Read => argv.extend(
            ["--tools", "Read,Glob,Grep", "--permission-prompts", "none"].map(String::from),
        ),
    }
    argv.extend(
        [
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
            "--safe-mode",
            "--no-session-persistence",
        ]
        .map(String::from),
    );
    Ok(ReaderPlan {
        argv,
        env: BTreeMap::new(),
        cwd: reader.cwd,
        stdin: Stdin::Words,
        files: Vec::new(),
        read: ReadAs::Whole,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Live;
    use serde_json::json;

    /// The process Claude Code's registry names in a conversation holds it, through the
    /// inbox it opens where it opens one, which keeps its own model. Each is stopped
    /// exactly: a background session through `claude stop`, asking nobody; a terminal by
    /// the ladder, once its person confirmed that very process. A background session
    /// between its turns is an owner that runs none, whatever its turn before came to.
    #[test]
    fn who_holds_a_conversation_follows_its_registry() {
        let me = std::process::id();
        let session = |socket: Option<&str>, job: Option<&str>| Live {
            pid: i32::try_from(me).unwrap(),
            socket: socket.map(PathBuf::from),
            job: job.map(str::to_owned),
            status: None,
        };
        let started = |_| Some(1_790_000_000_000);
        assert!(
            matches!(
                held_by("s", session(Some("/tmp/cc-socks/41.sock"), None), started),
                Holder::Person {
                    door: Some(Door::Keeps),
                    stop: HolderStop::Process { certain: true, .. },
                }
            ),
            "through its inbox, and never resumed beside it"
        );
        let Holder::Person {
            door: None,
            stop: HolderStop::Process { pid, how, .. },
        } = held_by("s", session(None, None), started)
        else {
            panic!("in a terminal with no inbox: the ladder stops it once its person says so");
        };
        assert_eq!((pid, how.as_str()), (me, IN_A_TERMINAL));
        let Holder::Person {
            door: None,
            stop: HolderStop::Owner(Some(token)),
        } = held_by("s", session(None, Some("6920e989")), started)
        else {
            panic!("a background session is stopped by Claude Code's own `claude stop`");
        };
        assert_eq!(Job::of(&token).unwrap().job, "6920e989");
        for status in ["busy", "waiting"] {
            let running = Live {
                status: Some(status.into()),
                ..session(Some("/tmp/cc-socks/41.sock"), Some("6920e989"))
            };
            assert!(
                matches!(
                    held_by("s", running, started),
                    Holder::Person {
                        stop: HolderStop::Owner(Some(_)),
                        ..
                    }
                ),
                "a turn runs while it is {status}"
            );
        }
        let between = Live {
            status: Some("idle".into()),
            ..session(Some("/tmp/cc-socks/41.sock"), Some("6920e989"))
        };
        assert_eq!(
            held_by("s", between.clone(), started),
            Holder::Person {
                door: Some(Door::Keeps),
                stop: HolderStop::Owner(None),
            },
            "its turn ended, failed or not: Steery's words go in through its inbox"
        );
        for ending in [session(None, Some("6920e989")), between] {
            assert!(matches!(
                held_by("s", ending, |_| None),
                Holder::Person {
                    stop: HolderStop::Beyond(_),
                    ..
                }
            ));
        }
    }

    /// A listing that names nothing of a conversation nobody is registered in says it is
    /// idle only where nobody holds its transcript, and that nobody is in it.
    #[test]
    fn a_sample_stands_on_the_listing_and_the_registry() {
        let idle = sample(&[], "s", None, 7).expect("listed nowhere: nobody in it");
        assert_eq!(idle.state, Execution::Finished);
        assert!(idle.vacant && idle.if_unheld);
        assert_eq!(idle.observed_at, 7);
        let working = sample(
            &[json!({"sessionId": "s", "pid": 3, "state": "working"})],
            "s",
            None,
            7,
        )
        .unwrap();
        assert_eq!(working.state, Execution::Running);
        assert!(!working.vacant && !working.if_unheld);
        let owner = registry::Strict {
            pid: 3,
            start: 1,
            job: None,
            kind: Some("interactive".into()),
        };
        let done = sample(
            &[json!({"sessionId": "s", "pid": 3, "state": "done"})],
            "s",
            Some(&owner),
            7,
        )
        .unwrap();
        assert!(!done.vacant, "its person may be reading the answer");
        assert!(sample(&[], "s", Some(&owner), 7).is_none());
        let failed = sample(
            &[json!({"sessionId": "s", "state": "failed", "error": "Credit balance is too low"})],
            "s",
            None,
            7,
        )
        .unwrap();
        assert_eq!(
            (failed.state, failed.error.as_deref()),
            (Execution::Failed, Some("Credit balance is too low"))
        );
    }

    /// A machine lists what `availableModels` allows: the user's own list where no managed
    /// file sets one, the managed list alone where one does. An alias goes when a model it
    /// may run is blocked (`best` with Fable out), `haiku` takes every effort, and a version
    /// entry turns its family's own entry off for the ids a turn may name. Each alias says the
    /// families it runs (`opusplan` both Opus and Sonnet), and a chosen concrete id none. Each
    /// model says whose road `ANTHROPIC_BASE_URL` puts it on: a company's gateway its own,
    /// OpenRouter another company's; settings that do not parse say none.
    #[test]
    fn the_allowlist_decides_what_is_listed_and_run() {
        let bench = crate::registry::tests::Scratch::new("allowlist");
        let root = bench.path();
        std::fs::write(
            root.join("settings.json"),
            r#"{"model": "opus", "availableModels": ["opus", "sonnet", "haiku"]}"#,
        )
        .unwrap();
        let named = |models: &[Model]| models.iter().map(|m| m.model.clone()).collect::<Vec<_>>();
        let users = listed(root, &[]);
        assert_eq!(
            named(&users),
            [
                "opus",
                "sonnet",
                "haiku",
                "opusplan",
                "opus[1m]",
                "sonnet[1m]"
            ]
        );
        let haiku = users.iter().find(|m| m.model == "haiku").unwrap();
        assert_eq!(haiku.thinking, EFFORT, "Haiku 5.5 takes up to max");
        let runs_of = |models: &[Model], name: &str| {
            models.iter().find(|m| m.model == name).unwrap().runs.clone()
        };
        assert_eq!(runs_of(&users, "opusplan"), ["opus", "sonnet"]);
        assert_eq!(runs_of(&users, "opus[1m]"), ["opus"]);
        assert_eq!(runs_of(&users, "opus"), ["opus"]);
        let managed = root.join("managed-settings.json");
        std::fs::write(
            &managed,
            r#"{"availableModels": ["sonnet", "claude-opus-4-8"]}"#,
        )
        .unwrap();
        let managed = [managed];
        assert_eq!(
            named(&listed(root, &managed)),
            ["opus", "sonnet", "opusplan", "opus[1m]", "sonnet[1m]"],
            "the managed list replaces the user's"
        );
        let allowed = allowed(&managed, root);
        let runs = |model: &str| allows(allowed.as_deref(), model);
        assert!(runs("claude-opus-4-8") && runs("claude-opus-4-8-20260101"));
        assert!(!runs("claude-opus-5-5") && !runs("claude-fable-5-1") && !runs("best"));
        let both = [String::from("opus"), String::from("claude-opus-4-8")];
        assert!(
            !allows(Some(&both), "claude-opus-5-5"),
            "a version entry turns its family's entry off"
        );
        assert!(allows(None, "claude-fable-5-1"), "no list, no limit");
        std::fs::write(root.join("settings.json"), r#"{"model": "claude-opus-5-5"}"#).unwrap();
        let chosen = listed(root, &[]);
        assert_eq!(chosen[0].model, "claude-opus-5-5", "the chosen id comes first");
        assert!(chosen[0].runs.is_empty(), "a concrete id runs itself");
        let road = |settings: &str| {
            std::fs::write(root.join("settings.json"), settings).unwrap();
            serde_json::to_value(Settings::read(root, &[]).and_then(|settings| settings.road().access()))
                .unwrap()
        };
        assert_eq!(
            road(r#"{"env": {"ANTHROPIC_BASE_URL": "https://llm.example.com/anthropic"}}"#),
            json!("configured")
        );
        assert_eq!(
            road(r#"{"env": {"ANTHROPIC_BASE_URL": "https://openrouter.ai/api"}}"#),
            json!("third_party")
        );
        assert_eq!(
            road(r#"{"env": {"ANTHROPIC_BASE_URL": "https://llm.example.com", "CLAUDE_CODE_USE_VERTEX": "1"}}"#),
            json!("third_party")
        );
        assert_eq!(road(r#"{"env": "#), Value::Null);
    }

    /// Only one person's input carrying the whole marker is a receipt; a marker quoted in
    /// an agent's words, a sub-agent's, or a longer name is none, and two are refused.
    #[test]
    fn a_receipt_is_one_input_carrying_the_whole_marker() {
        let user = |content: Value| {
            json!({"type": "user", "message": {"role": "user", "content": content}}).to_string()
        };
        let delta = |records: &[String]| format!("{}\n", records.join("\n"));
        let carried =
            |delta: &[u8], delivery: &str| receipt::carried(delta, delivery, input_carries);
        assert_eq!(
            carried(
                delta(&[user(json!("go steery-delivery:d1"))]).as_bytes(),
                "d1"
            ),
            Ok(true)
        );
        assert_eq!(
            carried(
                delta(&[user(
                    json!([{"type": "text", "text": "steery-delivery:d1."}])
                )])
                .as_bytes(),
                "d1"
            ),
            Ok(false),
            "followed by a dot it is a longer name"
        );
        assert_eq!(
            carried(
                delta(&[user(json!("steery-delivery:d10"))]).as_bytes(),
                "d1"
            ),
            Ok(false)
        );
        let peer = json!({"type": "user", "isMeta": true, "origin": {"kind": "peer"},
            "message": {"role": "user", "content": "steery-delivery:d1"}})
        .to_string();
        assert_eq!(carried(delta(&[peer]).as_bytes(), "d1"), Ok(true));
        let side = json!({"type": "user", "isSidechain": true,
            "message": {"role": "user", "content": "steery-delivery:d1"}})
        .to_string();
        let agent = json!({"type": "assistant",
            "message": {"role": "assistant", "content": "steery-delivery:d1"}})
        .to_string();
        assert_eq!(carried(delta(&[side, agent]).as_bytes(), "d1"), Ok(false));
        let twice = delta(&[
            user(json!("steery-delivery:d1")),
            user(json!("steery-delivery:d1")),
        ]);
        assert!(carried(twice.as_bytes(), "d1").is_err());
        assert_eq!(
            carried(user(json!("steery-delivery:d1")).as_bytes(), "d1"),
            Ok(false),
            "a record not yet ended is left for the next look"
        );
    }

    /// Words sent through the inbox while a turn runs are a queued prompt, which no `user`
    /// record repeats: that is the receipt, and the words are never handed again. A task's
    /// notice queued the same way, or a sub-agent's, is none. The records' shape as Claude
    /// Code 2.1.316 wrote them.
    #[test]
    fn words_queued_while_a_turn_runs_are_their_receipt() {
        let queued = |origin: &str, mode: &str, sidechain: bool| {
            json!({"type": "attachment", "isSidechain": sidechain, "uuid": "1a08",
                "timestamp": "2026-10-31T07:46:00.397Z",
                "attachment": {"type": "queued_command", "commandMode": mode, "isMeta": true,
                    "origin": {"kind": origin, "from": "unknown"},
                    "prompt": "Another Claude session sent a message:\nsteery-delivery:d1 read it back"}})
            .to_string()
        };
        let carried = |record: String| {
            receipt::carried(format!("{record}\n").as_bytes(), "d1", input_carries)
        };
        assert_eq!(carried(queued("peer", "prompt", false)), Ok(true));
        assert_eq!(carried(queued("human", "prompt", false)), Ok(true));
        assert_eq!(
            carried(queued("task-notification", "task-notification", false)),
            Ok(false)
        );
        assert_eq!(carried(queued("peer", "prompt", true)), Ok(false));
    }

    /// Every switch the reader claims is passed, and nothing that writes or skips a
    /// check is.
    #[test]
    fn claude_code_is_started_with_nothing_of_the_machines_own() {
        if crate::binary().is_none() {
            return;
        }
        for tools in [ReaderTools::None, ReaderTools::Read] {
            let plan = reader(Reader {
                system: Some("read".into()),
                model: Some("claude-haiku-4-5".into()),
                thinking: Some("low".into()),
                tools,
                cwd: PathBuf::from("/tmp"),
                asked: "q".into(),
            })
            .unwrap();
            let args = &plan.argv;
            for expected in [
                "--print",
                "--tools",
                "--strict-mcp-config",
                "--mcp-config",
                "--safe-mode",
                "--no-session-persistence",
                "--system-prompt",
                "--effort",
            ] {
                assert!(args.iter().any(|arg| arg == expected), "missing {expected}");
            }
            let at = |flag: &str| &args[args.iter().position(|arg| arg == flag).unwrap() + 1];
            assert_eq!(at("--model"), "claude-haiku-4-5");
            assert_eq!(at("--mcp-config"), r#"{"mcpServers":{}}"#);
            match tools {
                ReaderTools::None => assert_eq!(at("--tools"), "", "its \"no tools\""),
                ReaderTools::Read => assert_eq!(at("--tools"), "Read,Glob,Grep"),
            }
            for forbidden in [
                "--dangerously-skip-permissions",
                "--add-dir",
                "--allowedTools",
                "--allowed-tools",
                "--ide",
                "--chrome",
            ] {
                assert!(
                    !args.iter().any(|arg| arg == forbidden),
                    "passes {forbidden}"
                );
            }
            assert_eq!(plan.stdin, Stdin::Words);
        }
    }

    #[test]
    fn a_conversation_is_filed_under_its_configuration() {
        assert_eq!(
            config_root(Path::new("/h/.claude/projects/-w/x.jsonl")),
            Some(Path::new("/h/.claude"))
        );
        assert_eq!(config_root(Path::new("/h/.claude/other/-w/x.jsonl")), None);
        assert!(uuid("6920e989-aa9e-467c-9b64-569ba2ca6059"));
        assert!(!uuid("--fork-session-aa9e-467c-9b64-569ba2ca"));
        assert!(!plain_job("-w") && plain_job("6b44d2be"));
        assert_eq!(quoted("it's"), r"'it'\''s'");
    }

    /// What a person runs is what Claude Code gets: the folder entered, the configuration
    /// the conversation is filed under, the conversation, each one literal word whatever
    /// it holds.
    #[test]
    fn the_command_runs_literally_in_its_folder_and_configuration() {
        const ID: &str = "11111111-1111-4111-8111-111111111111";
        let bench = crate::registry::tests::Scratch::new("terminal");
        let cwd = bench.path().join("it's $HOME; work");
        let root = bench.path().join("claude's $(touch nope)");
        let bin = bench.path().join("bin");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        crate::tests::stand_in(
            &bin.join("claude"),
            "#!/bin/sh\npwd\necho \"$CLAUDE_CONFIG_DIR\"\nfor arg in \"$@\"; do echo \"$arg\"; done\n",
        );
        let transcript = root.join(format!("projects/w/{ID}.jsonl"));
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "user", "cwd": cwd, "entrypoint": "cli", "sessionId": ID,
                    "message": {"role": "user", "content": "go"}})
            ),
        )
        .unwrap();
        let store = Store::new(root.clone());
        let opened = terminal(
            bench.path(),
            &store,
            Terminal {
                external_id: ID.into(),
                cwd: cwd.clone(),
                holder: None,
            },
        )
        .unwrap();
        assert_eq!(
            opened.app, None,
            "a terminal's conversation opens in a terminal"
        );
        let ran = std::process::Command::new("/bin/sh")
            .args(["-c", &opened.command])
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .output()
            .unwrap();
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert_eq!(
            String::from_utf8(ran.stdout).unwrap(),
            format!("{}\n{}\n--resume\n{ID}\n", cwd.display(), root.display())
        );
        assert!(!cwd.join("nope").exists());
        for (id, folder) in [(ID, "relative"), ("--fork", "/w"), ("a b", "/w")] {
            assert!(
                terminal(
                    bench.path(),
                    &store,
                    Terminal {
                        external_id: id.into(),
                        cwd: PathBuf::from(folder),
                        holder: None,
                    },
                )
                .is_err(),
                "{id} in {folder}"
            );
        }
    }

    #[test]
    fn host_available_models_defers_to_post_mount_validation() {
        let bench = crate::registry::tests::Scratch::new("defer-models");
        let host_root = bench.path().join("host-claude");
        let bundle_root = bench.path().join("bundle-claude");
        let config = bench.path().join("steery");
        let turn_dir = bench.path().join("turn");
        let bin = bench.path().join("bin");
        for dir in [&host_root, &bundle_root, &config, &turn_dir, &bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Host restricts availableModels to sonnet only; bundle allows opus.
        std::fs::write(
            host_root.join("settings.json"),
            r#"{"availableModels":["sonnet"]}"#,
        )
        .unwrap();
        std::fs::write(
            bundle_root.join("settings.json"),
            r#"{"availableModels":["opus"]}"#,
        )
        .unwrap();
        crate::tests::stand_in(&bin.join("claude"), "#!/bin/sh\necho '2.1.350'\n");

        let saved_path = std::env::var_os("PATH");
        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        }
        let store = Store::new(host_root.clone());
        let launched = start(
            &store,
            &config,
            Start {
                act: Act::New,
                external_id: None,
                cwd: bench.path().to_path_buf(),
                folder: turn_dir,
                worktree: false,
                model: Some("opus".into()),
                thinking: None,
                reads: Vec::new(),
                bare: None,
                session_key: None,
            },
        );
        unsafe {
            match saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
        let plan = launched.expect("host availableModels must not refuse pre-mount");
        assert!(plan.argv.iter().any(|arg| arg == "opus"));

        // Post-mount validation against bundle root allows opus and rejects sonnet.
        assert!(validate_model(&bundle_root, Some("opus")).is_ok());
        let err = validate_model(&bundle_root, Some("sonnet"))
            .expect_err("bundle availableModels must refuse disallowed model post-mount");
        assert_eq!(
            crate::agents::refusal_of(&err),
            steery_sdk::refusal::MODEL_MISSING
        );
    }
}
