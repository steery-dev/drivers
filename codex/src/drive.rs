//! Codex at drive and live: who holds a thread, what can be proved of it now, the launch
//! plan of a turn and the lines it writes, stopping a native owner's turn, receipts, the
//! terminal command, models, the one-shot reader, and words and picks for a thread a
//! native owner holds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};
use steery_driver_common::receipt::{DELIVERED, marked};
use steery_sdk::wire::capacity::Capacity;
use steery_sdk::wire::harness::{
    Access, Act, BareTools, Beyond, Door, Ended, Execution, Failure, FailureKind, Held, HeldBy,
    Holder, HolderStop, Launch, Look, Looked, Marked, Model, Models, Pick, Picked, ReadAs, Reader,
    ReaderPlan, ReaderRead, ReaderTools, Receipt, ReceiptFind, ReceiptMark, Said, Sampled, Say,
    SayMode, Start, Stdin, Stop, Stopped, Stream, Terminal, TerminalCommand, Text, TurnLine,
    TurnRead, TurnState,
};
use steery_sdk::{Error, refusal};

use crate::appserver::AppServer;
use crate::native::{self, Owner, Words};
use crate::rollout::Store;
use crate::router::{self, Followers, Took};
use crate::says::{self, Taken, Waiting};

/// What a thread an app server has loaded with no window owning it says: the app is never
/// quit for one thread, since it serves every other it has (decided 2026-10-06).
const APP_LOADED: &str =
    "The Codex app has it loaded with no window. Open it in a Codex window, or use Fork.";
/// How much of a rollout's end is read for where its conversation stands.
pub(crate) const LATEST: u64 = 256 * 1024;
/// The stop's graceful step must be done within the runtime's bound for `stop`.
const STOP_WITHIN: std::time::Duration = std::time::Duration::from_millis(2500);
/// How long a say has to read the thread's newest turn before its words go.
const BEFORE_WITHIN: std::time::Duration = std::time::Duration::from_secs(3);
/// The waits between looks for the turns of says Codex took unnamed, about two minutes
/// in all: a turn that took them is in the thread's history once it began.
const WATCH_AFTER: [u64; 8] = [500, 1_000, 2_000, 4_000, 8_000, 15_000, 30_000, 60_000];

/// What drive needs: Codex's home and conversations, its binary, and the followers.
pub struct Drive {
    pub home: PathBuf,
    pub config: PathBuf,
    pub runtime_release: String,
    pub store: Arc<Store>,
    pub followers: Arc<Followers>,
}

pub(crate) fn binary() -> Result<PathBuf, Error> {
    crate::home::binary()
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "codex is not installed here"))
}

fn uuid(id: &str) -> Result<(), Error> {
    uuid::Uuid::parse_str(id)
        .map(|_| ())
        .map_err(|_| {
            steery_driver_common::outcome::unclassified(format!("{id} is not a Codex thread"))
        })
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Mark {
    home: PathBuf,
    queue: bool,
    before: Option<String>,
    // Steery may have taken the mark before a driver update.
    #[serde(default)]
    thread: Option<String>,
    #[serde(default)]
    seen: Vec<String>,
}

/// The native owner of a thread now, and the turn it runs.
enum Owned {
    /// The window of the Codex app that owns it.
    Window(Option<String>),
    /// A running app server of the thread's home, whose queue holds it.
    Queue(Option<String>),
}

/// What a stop's step came to.
enum Halt {
    /// The owner runs no turn.
    Idle,
    /// The turn running is not the one the say named, or which it is cannot be told.
    Other(String),
    /// The turn, as Codex lists it after the interrupt.
    Ended {
        thread: String,
        turn: String,
        after: native::Turn,
    },
}

impl Drive {
    /// The home a thread's rollout is filed under: `<home>/sessions/<yyyy>/<mm>/<dd>/`.
    fn thread_home(&self, thread: &str) -> Result<PathBuf, Error> {
        let file = self.store.current(thread)?;
        let sessions = file
            .ancestors()
            .nth(4)
            .filter(|dir| dir.file_name().is_some_and(|n| n == "sessions"));
        Ok(sessions
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.store.root().to_owned()))
    }

    /// Who owns `thread` natively now, asked of the app's router and of the running app
    /// server of its home; with the turn each runs, where it says.
    async fn owned(&self, thread: &str) -> Option<Owned> {
        let home = self.thread_home(thread).ok()?;
        let binary = crate::home::binary()?;
        let queued = tokio::time::timeout(native::WITHIN, async {
            let mut server = native::queue(&binary, &home, thread).await.ok()?;
            let latest = native::latest(&mut server, thread).await.ok();
            server.close().await;
            Some(
                latest
                    .flatten()
                    .filter(native::Turn::running)
                    .map(|turn| turn.id),
            )
        })
        .await
        .ok()
        .flatten();
        if let Some(turn) = queued {
            return Some(Owned::Queue(turn));
        }
        if home != self.store.root() {
            return None;
        }
        let router = self.followers.router()?.to_owned();
        let window = match self.followers.execution(thread) {
            Some(execution) => Some(execution),
            None if router::owns(&router, thread).await => None,
            None => return None,
        };
        if window.is_some_and(|execution| execution != Execution::Running) {
            return Some(Owned::Window(None));
        }
        let turn = tokio::time::timeout(native::WITHIN, async {
            let mut server = native::reader(&binary, &home).await.ok()?;
            let latest = native::latest(&mut server, thread).await.ok().flatten();
            server.close().await;
            latest
        })
        .await
        .ok()
        .flatten();
        Some(Owned::Window(
            turn.filter(native::Turn::running).map(|turn| turn.id),
        ))
    }

    /// `held`: a native owner, through which the thread takes words and applies a pick
    /// and which stops its turn itself; else where the runtime looks, an app server that
    /// has it loaded being beyond reach.
    pub async fn held(&self, held: Held) -> Result<HeldBy, Error> {
        let thread = &held.external_id;
        let transcripts = self.store.transcripts(thread).unwrap_or_default();
        if !transcripts.is_empty() {
            let home = self.thread_home(thread)?;
            match self.owned(thread).await {
                Some(Owned::Window(turn)) => {
                    return Ok(HeldBy::Holder(Holder::Person {
                        door: Some(Door::Picks),
                        stop: HolderStop::Owner(turn.map(|turn| {
                            Owner::App {
                                thread: thread.clone(),
                                turn,
                            }
                            .token()
                        })),
                    }));
                }
                Some(Owned::Queue(turn)) => {
                    return Ok(HeldBy::Holder(Holder::Person {
                        door: Some(Door::Picks),
                        stop: HolderStop::Owner(turn.map(|turn| {
                            Owner::Queue {
                                home,
                                thread: thread.clone(),
                                turn,
                            }
                            .token()
                        })),
                    }));
                }
                None => {}
            }
        }
        Ok(HeldBy::Look(Looked {
            look: Look {
                transcripts,
                strays: false,
                beyond: vec![Beyond {
                    arg: Some("app-server".into()),
                    line: APP_LOADED.into(),
                }],
            },
        }))
    }

    /// `idle`: the owning window's or app server's own state of the thread, with the
    /// model, thinking and turn times its rollout and app server say; else where its
    /// rollout says it stands, which holds only while nothing holds the rollout. A thread a
    /// running app server owns is followed through it from here, so its live state is said
    /// as it changes ([`Followers::queued`]).
    pub async fn idle(&self, held: Held) -> Result<Sampled, Error> {
        let thread = &held.external_id;
        let now = crate::home::now();
        // What the rollout says is kept while it stands; when it was looked at is now.
        let tail = || self.store.latest(thread, LATEST).unwrap_or_default();
        if let Some(execution) = self.followers.execution(thread) {
            if let (Ok(home), Some(binary)) = (self.thread_home(thread), crate::home::binary()) {
                self.followers.queued(thread, &home, &binary);
            }
            return Ok(Sampled {
                sample: Some(tail().owned(execution, now)),
            });
        }
        if let (Ok(home), Some(binary)) = (self.thread_home(thread), crate::home::binary()) {
            let queued = tokio::time::timeout(native::WITHIN, async {
                let mut server = native::queue(&binary, &home, thread).await.ok()?;
                let queued = router::look(&mut server, thread).await.ok();
                server.close().await;
                queued
            })
            .await
            .ok()
            .flatten();
            if let Some(queued) = queued {
                self.followers.queued(thread, &home, &binary);
                let execution = if queued.running || queued.pending {
                    Execution::Running
                } else {
                    Execution::Finished
                };
                let mut sample = tail().owned(execution, now);
                sample.model = queued.model.or(sample.model);
                sample.thinking = queued.thinking.or(sample.thinking);
                return Ok(Sampled {
                    sample: Some(sample),
                });
            }
        }
        Ok(Sampled {
            sample: self
                .store
                .latest(thread, LATEST)
                .ok()
                .and_then(|tail| tail.sample(now)),
        })
    }

    /// `start`: the launch plan of a turn, which runs this binary in its turn mode
    /// speaking to `codex app-server`.
    pub fn start(&self, start: Start) -> Result<Launch, Error> {
        if start.bare.is_none()
            && let Some(why) =
                steery_driver_common::program::runtime_mismatch(&self.runtime_release)
        {
            return Err(Error::refused(steery_sdk::refusal::Word::StartFailed, why));
        }
        let codex = binary()?;
        let act = match start.act {
            Act::Continue => "continue",
            Act::Fork => "fork",
            Act::New => "new",
            Act::Hand => {
                return Err(Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, "Codex has no hand-over"));
            }
        };
        let mut rollout = None;
        if start.act != Act::New {
            let id = start.external_id.as_deref().ok_or_else(|| {
                Error::invalid(format!("a {act} must name the conversation it acts on"))
            })?;
            uuid(id)?;
            rollout = Some(self.store.current(id)?);
            // Codex resumes a thread in the folder it opened in, whatever folder the turn
            // runs from: where that folder is gone, every command of the turn fails to
            // start ("No such file or directory"), and Codex finishes the turn anyway.
            if start.act == Act::Continue
                && let Some(place) = self.store.place(id)?
                && !place.is_dir()
            {
                return Err(Error::refused(steery_sdk::refusal::Word::NoPlace, format!(
                    "{} is gone, and Codex can resume the conversation only there",
                    place.display()
                )));
            }
        }
        if !start.cwd.is_absolute() || !start.folder.is_absolute() {
            return Err(Error::invalid("the folders must be absolute paths"));
        }
        let program = std::env::current_exe().map_err(|e| {
            Error::refused(steery_sdk::refusal::Word::StartFailed, format!("cannot find this driver's own path: {e}"))
        })?;
        let door = std::fs::read_to_string(crate::setup::door_file(&self.config))
            .ok()
            .map(|s| steery_driver_common::door::strip_url_token(s.trim()))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("STEERY_DOOR")
                    .ok()
                    .map(|s| steery_driver_common::door::strip_url_token(s.trim()))
                    .filter(|s| !s.is_empty())
            });
        let (bare, bare_file, bare_tools) = match start.bare {
            Some(bare) => {
                if bare.tools == BareTools::None || door.is_some() {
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
                    (None, Some(file), bare.tools)
                } else {
                    (Some(bare.system), None, bare.tools)
                }
            }
            None => (None, None, BareTools::Shell),
        };
        let held = door.is_some();
        let asked = crate::turn::Asked {
            codex,
            act: act.to_owned(),
            rollout,
            id: (start.act != Act::New)
                .then(|| start.external_id.clone())
                .flatten(),
            worktree: start.worktree && start.act != Act::Continue,
            model: start.model,
            thinking: start.thinking,
            inbox: (!held).then(|| start.folder.join("inbox")),
            bare,
            bare_file,
            bare_tools,
            door,
            steery_config: Some(self.config.clone()),
            folder: Some(start.folder),
        };
        let mut argv = vec![program.to_string_lossy().into_owned(), "turn".to_owned()];
        argv.extend(asked.args());
        Ok(Launch {
            argv,
            env: BTreeMap::new(),
            cwd: start.cwd,
            stdin: if held { Stdin::Held } else { Stdin::Words },
            inbox: !held,
        })
    }

    /// `stop`: the owner's own way to end the turn it runs, seen to end. A terminal
    /// Codex has no such way: the runtime's signals are its stop. Naming a say, only the
    /// turn its words went into is stopped, through the window or app server that owns
    /// the thread now where the holder is a terminal Codex.
    pub async fn stop(&self, stop: Stop) -> Result<Stopped, Error> {
        let not_stopped = |line: String| Error::refused(steery_sdk::refusal::Word::NotStopped, line);
        let idle = Stopped {
            stopped: false,
            proof: None,
        };
        let token = match &stop.holder {
            Holder::Person {
                stop: HolderStop::Owner(Some(token)),
                ..
            } => Some(token),
            Holder::Person {
                stop: HolderStop::Owner(None),
                ..
            }
            | Holder::Nobody { .. } => return Ok(idle),
            _ if stop.say.is_none() => return Ok(idle),
            _ => None,
        };
        let given = token
            .map(|token| {
                Owner::parse(token)
                    .ok_or_else(|| Error::invalid("an owner token this driver did not give"))
            })
            .transpose()?;
        let codex = binary()?;
        let thread = &stop.external_id;
        let stopping = async {
            let owner = match given {
                Some(owner) => owner,
                None => match self.owned(thread).await {
                    Some(Owned::Window(Some(turn))) => Owner::App {
                        thread: thread.clone(),
                        turn,
                    },
                    Some(Owned::Queue(Some(turn))) => Owner::Queue {
                        home: self
                            .thread_home(thread)
                            .map_err(|_| "the thread is gone".to_owned())?,
                        thread: thread.clone(),
                        turn,
                    },
                    Some(Owned::Window(None) | Owned::Queue(None)) => return Ok(Halt::Idle),
                    None => {
                        return Err(
                            "Codex in a terminal has no stop of its own for one turn".to_owned()
                        );
                    }
                },
            };
            self.halt(&codex, &owner, stop.say.as_deref()).await
        };
        let halted = tokio::time::timeout(STOP_WITHIN, stopping)
            .await
            .map_err(|_| not_stopped("Codex did not interrupt its turn in time".into()))?
            .map_err(not_stopped)?;
        let (thread, turn, after) = match halted {
            Halt::Idle => return Ok(idle),
            Halt::Other(line) => return Err(Error::refused(steery_sdk::refusal::Word::OtherTurn, line)),
            Halt::Ended {
                thread,
                turn,
                after,
            } => (thread, turn, after),
        };
        if !after.ended() {
            return Err(not_stopped(format!(
                "Codex turn {turn} is still {}",
                after.status
            )));
        }
        let says = self.followers.says();
        if says.ended(&thread, Some(&turn), None, crate::home::now(), false, None) {
            self.followers.said(&thread);
        }
        Ok(Stopped {
            stopped: true,
            proof: Some(format!(
                "Codex thread {thread} turn {turn} is {}",
                after.status
            )),
        })
    }

    /// Interrupt the turn `owner` runs, the owner's own way, and read it again after; with
    /// `say`, only where that say's words went into it.
    async fn halt(&self, codex: &Path, owner: &Owner, say: Option<&str>) -> Result<Halt, String> {
        let (thread, turn, mut server) = match owner {
            Owner::App { thread, turn } => {
                let home = self
                    .thread_home(thread)
                    .map_err(|_| "the thread is gone".to_owned())?;
                (
                    thread,
                    turn,
                    native::Server::Pooled(native::reader(codex, &home).await?),
                )
            }
            Owner::Queue { home, thread, turn } => (
                thread,
                turn,
                native::Server::Owned(native::queue(codex, home, thread).await?),
            ),
        };
        let halted = self.halt_in(&mut server, owner, thread, turn, say).await;
        server.close().await;
        halted
    }

    async fn halt_in(
        &self,
        server: &mut AppServer,
        owner: &Owner,
        thread: &str,
        turn: &str,
        say: Option<&str>,
    ) -> Result<Halt, String> {
        if let Some(say) = say {
            let says = self.followers.says();
            if says.taken(thread, say) == Taken::Waiting
                && says::tie_waiting(says, server, thread).await?
            {
                self.followers.said(thread);
            }
            match says.taken(thread, say) {
                Taken::Turn(took) if took == turn => {}
                Taken::Turn(took) => {
                    return Ok(Halt::Other(format!(
                        "Codex runs turn {turn}. The words of say {say} went into turn {took}."
                    )));
                }
                Taken::Waiting | Taken::Unknown => {
                    return Ok(Halt::Other(format!(
                        "Codex runs turn {turn}. The driver does not know which turn took the \
                         words of say {say}."
                    )));
                }
            }
        }
        let found = native::find(server, thread, turn)
            .await?
            .ok_or("the turn is gone from Codex's history")?;
        if !found.ended() {
            match owner {
                Owner::App { .. } => {
                    let router = self
                        .followers
                        .router()
                        .ok_or("the Codex app's router is gone")?
                        .to_owned();
                    let mut app = router::App::open(&router)
                        .await
                        .map_err(|e| e.to_string())?;
                    app.interrupt(thread, turn).await?;
                }
                Owner::Queue { .. } => {
                    server
                        .call(
                            "turn/interrupt",
                            json!({"threadId": thread, "turnId": turn}),
                        )
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        let after = native::find(server, thread, turn)
            .await?
            .ok_or("the turn is gone")?;
        Ok(Halt::Ended {
            thread: thread.to_owned(),
            turn: turn.to_owned(),
            after,
        })
    }

    /// Read the input boundary before a steer can add to a running turn.
    pub async fn mark(&self, mark: ReceiptMark) -> Result<Marked, Error> {
        let thread = &mark.external_id;
        uuid(thread)?;
        let home = self.thread_home(thread)?;
        let codex = binary()?;
        let marked = tokio::time::timeout(native::WITHIN, async {
            let mut server = native::history(&codex, &home, thread, true)
                .await
                .map_err(steery_driver_common::outcome::failed)?;
            let queue = matches!(&server, native::Server::Owned(_));
            let before = native::point(&mut server, thread).await;
            server.close().await;
            let (before, seen) = match before? {
                Some(point) => (Some(point.turn), point.seen),
                None => (None, Vec::new()),
            };
            Ok::<_, Error>(Mark {
                home,
                queue,
                before,
                thread: Some(thread.clone()),
                seen,
            })
        })
        .await
        .map_err(|_| {
            Error::refused(steery_sdk::refusal::Word::NoAnswer, "Codex did not list the thread's turns in time")
        })??;
        Ok(Marked {
            mark: serde_json::to_string(&marked).map_err(|e| Error::invalid(e.to_string()))?,
        })
    }

    /// Find a single new input and the owner that ran it.
    pub async fn find(&self, find: ReceiptFind) -> Result<Receipt, Error> {
        let thread = &find.external_id;
        uuid(thread)?;
        let mark: Mark = serde_json::from_str(&find.mark)
            .map_err(|_| Error::invalid("a mark this driver did not give"))?;
        let home = self.thread_home(thread)?;
        if mark.home != home || mark.thread.as_ref().is_some_and(|id| id != thread) {
            return Err(Error::invalid("the mark belongs to another thread"));
        }
        let before = mark.before.map(|turn| native::Point {
            turn,
            seen: mark.seen,
        });
        let marker = format!("{DELIVERED}{}", find.delivery);
        let codex = binary()?;
        let found = tokio::time::timeout(std::time::Duration::from_secs(18), async {
            let mut server = native::history(&codex, &home, thread, mark.queue).await?;
            let queued = matches!(&server, native::Server::Owned(_));
            let found = native::carrying(&mut server, thread, before.as_ref(), &marker).await;
            server.close().await;
            Ok::<_, String>((found?, queued))
        })
        .await
        .map_err(|_| {
            Error::refused(steery_sdk::refusal::Word::NoAnswer, "Codex did not list the thread's turns in time")
        })?
        .map_err(steery_driver_common::outcome::failed)?;
        let (turn, queued) = found;
        Ok(Receipt {
            found: turn.is_some(),
            owner: turn.map(|turn| match queued {
                true => Owner::Queue {
                    home,
                    thread: thread.clone(),
                    turn,
                }
                .token(),
                false => Owner::App {
                    thread: thread.clone(),
                    turn,
                }
                .token(),
            }),
        })
    }

    /// `say`: words through the window of the app that owns the thread, which takes them
    /// as typed into its composer; else into the queue of the running app server that owns
    /// it, which acknowledges and does not confirm. Neither names the turn that took them:
    /// a say with an id is tied to its turn once the thread's history has it.
    pub async fn say(&self, say: Say) -> Result<Said, Error> {
        let thread = &say.external_id;
        uuid(thread)?;
        if say.mode == SayMode::Immediate
            && let Some(Owned::Window(Some(_)) | Owned::Queue(Some(_))) = self.owned(thread).await
        {
            return Err(steery_driver_common::outcome::busy(steery_sdk::refusal::BusyHolder::Unknown, "Codex runs a turn in it"));
        }
        let waiting = match &say.id {
            Some(id) => self.waiting(thread, &say.words, id).await,
            None => None,
        };
        if let Some(router) = self.followers.router().map(Path::to_path_buf) {
            let picked = self.followers.picked(thread);
            let took = async {
                let mut app = router::App::open(&router).await.ok()?;
                Some(
                    app.say(
                        thread,
                        &say.words,
                        picked.model.as_deref(),
                        picked.effort.as_deref(),
                    )
                    .await,
                )
            }
            .await;
            match took {
                Some(Took::Yes) => {
                    self.followers.applied(thread, &picked);
                    self.watch(thread, waiting);
                    return Ok(Said { took: true });
                }
                Some(Took::No(word, line)) => {
                    return Err(Error::outcome(steery_driver_common::outcome::of(
                        steery_driver_common::outcome::word(word),
                        &line,
                        None,
                        &steery_driver_common::outcome::Spent::default(),
                    )));
                }
                Some(Took::Nobody) | None => {}
            }
        }
        let home = self.thread_home(thread)?;
        let codex = binary()?;
        let queued = tokio::time::timeout(native::WITHIN, async {
            let mut server = native::queue(&codex, &home, thread).await.ok()?;
            let added = server
                .call(
                    "thread/queue/add",
                    json!({"threadId": thread,
                           "input": [{"type": "text", "text": say.words, "text_elements": []}],
                           "clientUserMessageId": uuid::Uuid::new_v4().to_string()}),
                )
                .await;
            server.close().await;
            Some(added)
        })
        .await
        .ok()
        .flatten();
        match queued {
            // A queue's acknowledgement is not delivery: the runtime looks for the words.
            Some(Ok(_)) => {
                self.followers.queued(thread, &home, &codex);
                self.watch(thread, waiting);
                Ok(Said { took: false })
            }
            Some(Err(failed)) => Err(steery_driver_common::outcome::failed(failed.to_string())),
            None => Err(Error::refused(steery_sdk::refusal::Word::NoDoor, "no Codex window or app server takes words for it now")),
        }
    }

    /// The say `id` about to put `words` into `thread`, to be tied to the turn that takes
    /// them. Words of no delivery are matched only past the thread's point before them, so
    /// none where that cannot be read.
    async fn waiting(&self, thread: &str, words: &str, id: &str) -> Option<Waiting> {
        let words = Words::of(words, id);
        let before = match &words {
            Words::Marker(_) => None,
            Words::Text(_) => {
                let home = self.thread_home(thread).ok()?;
                let codex = binary().ok()?;
                tokio::time::timeout(BEFORE_WITHIN, async {
                    let mut server = native::reader(&codex, &home).await.ok()?;
                    let point = native::point(&mut server, thread).await;
                    server.close().await;
                    point.ok()
                })
                .await
                .ok()
                .flatten()?
            }
        };
        Some(Waiting {
            say: id.to_owned(),
            words,
            before,
            at: crate::home::now(),
        })
    }

    /// Look for the turn of a say whose words went, a while, and say the thread's state
    /// again once it is tied.
    fn watch(&self, thread: &str, waiting: Option<Waiting>) {
        let Some(waiting) = waiting else {
            return;
        };
        let says = self.followers.says();
        says.wait(thread, waiting);
        let (Ok(home), Ok(codex)) = (self.thread_home(thread), binary()) else {
            return;
        };
        let followers = Arc::clone(&self.followers);
        let thread = thread.to_owned();
        tokio::spawn(async move {
            for after in WATCH_AFTER {
                tokio::time::sleep(std::time::Duration::from_millis(after)).await;
                let says = followers.says();
                if says.waiting(&thread).is_empty() {
                    return;
                }
                if !says.look(&thread) {
                    continue;
                }
                let changed = tokio::time::timeout(native::WITHIN, async {
                    let mut server = native::reader(&codex, &home).await?;
                    let changed = says::tie_waiting(says, &mut server, &thread).await;
                    server.close().await;
                    changed
                })
                .await;
                says.looked(&thread);
                if matches!(changed, Ok(Ok(true))) {
                    followers.said(&thread);
                }
            }
        });
    }

    /// `pick`: a model and effort for the thread's next turns, set on the running app
    /// server that owns it (`thread/settings/update`) once its own list has them. Codex
    /// takes any model there and fails only at the turn, so the pick is checked first. A
    /// thread a window of the app owns takes a pick only with a turn's words
    /// (`thread-follower-start-turn`): the pick is checked against the list of an app
    /// server of the driver's own, and kept for the next words Steery says there.
    pub async fn pick(&self, pick: Pick) -> Result<Picked, Error> {
        let thread = &pick.external_id;
        uuid(thread)?;
        let home = self.thread_home(thread)?;
        let codex = binary()?;
        let unsupported = || {
            Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, "only a Codex app server or window that owns the thread applies a pick")
        };
        let queued = tokio::time::timeout(native::WITHIN, native::queue(&codex, &home, thread))
            .await
            .ok()
            .and_then(Result::ok);
        let Some(mut server) = queued else {
            if self.followers.execution(thread).is_none() {
                return Err(unsupported());
            }
            return self.pick_window(&pick, &codex, &home).await;
        };
        let result = async {
            let listed = list(&mut server)
                .await
                .map_err(steery_driver_common::outcome::failed)?;
            let read = server
                .call(
                    "thread/read",
                    json!({"threadId": thread, "includeTurns": false}),
                )
                .await
                .map_err(|e| steery_driver_common::outcome::failed(e.to_string()))?;
            let model = pick.model.clone().or_else(|| {
                read.pointer("/thread/model")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            offered(&listed, &pick, model.as_deref().unwrap_or_default())?;
            let mut settings = json!({"threadId": thread});
            if let Some(model) = &pick.model {
                settings["model"] = json!(model);
            }
            if let Some(effort) = &pick.thinking {
                settings["effort"] = json!(effort);
            }
            server
                .call("thread/settings/update", settings)
                .await
                .map_err(|e| steery_driver_common::outcome::failed(e.to_string()))?;
            let read = server
                .call(
                    "thread/read",
                    json!({"threadId": thread, "includeTurns": false}),
                )
                .await
                .map_err(|e| steery_driver_common::outcome::failed(e.to_string()))?;
            Ok(Picked {
                model: read
                    .pointer("/thread/model")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                thinking: read
                    .pointer("/thread/reasoningEffort")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or(pick.thinking.clone()),
            })
        }
        .await;
        server.close().await;
        result
    }

    /// A pick for a thread a window owns: checked against the models an app server of
    /// the driver's own lists, and kept for the next words Steery says through the window,
    /// which start their turn on it. Read back as what that turn starts on: the pick, else
    /// what the rollout last ran on.
    async fn pick_window(&self, pick: &Pick, codex: &Path, home: &Path) -> Result<Picked, Error> {
        let thread = &pick.external_id;
        let listed = tokio::time::timeout(native::WITHIN, async {
            let mut server = native::reader(codex, home).await?;
            let listed = list(&mut server).await;
            server.close().await;
            listed
        })
        .await
        .map_err(|_| Error::refused(steery_sdk::refusal::Word::NoAnswer, "Codex did not list its models in time"))?
        .map_err(steery_driver_common::outcome::failed)?;
        let kept = self.followers.picked(thread);
        let tail = self.store.latest(thread, LATEST).unwrap_or_default();
        let model = pick
            .model
            .clone()
            .or(kept.model.clone())
            .or(tail.model.clone());
        offered(&listed, pick, model.as_deref().unwrap_or_default())?;
        let picked = router::Picked {
            model: pick.model.clone().or(kept.model),
            effort: pick.thinking.clone().or(kept.effort),
        };
        self.followers.pick(thread, picked.clone());
        Ok(Picked {
            model,
            thinking: picked.effort.or(tail.thinking),
        })
    }

    /// `terminal`: `codex resume <thread>` in its folder, under the home its rollout is
    /// filed in; the app opens it at its own address.
    pub fn terminal(&self, terminal: Terminal) -> Result<TerminalCommand, Error> {
        let id = &terminal.external_id;
        uuid(id)?;
        let home = self.thread_home(id)?;
        let cwd = terminal
            .cwd
            .to_str()
            .filter(|_| terminal.cwd.is_absolute())
            .ok_or_else(|| Error::invalid("the folder is not an absolute UTF-8 path"))?;
        let mut command = format!("cd {} && ", quoted(cwd));
        if home != crate::home::default_root(&self.home) {
            let home = home
                .to_str()
                .ok_or_else(|| Error::invalid("Codex's home is not UTF-8"))?;
            command.push_str(&format!("CODEX_HOME={} ", quoted(home)));
        }
        command.push_str(&format!("codex resume {id}"));
        let line = match &terminal.holder {
            Some(Holder::Person { door: Some(_), .. }) => Some(
                "The Codex app has it open. A terminal beside it cannot resume it while the app \
                 writes it."
                    .to_owned(),
            ),
            Some(Holder::Person { .. }) => Some(
                "Codex has it open already. A second Codex cannot resume it while the first \
                 writes it."
                    .to_owned(),
            ),
            _ => None,
        };
        Ok(TerminalCommand {
            command,
            app: Some(format!("codex://threads/{id}")),
            line,
        })
    }

    /// `models`: what Codex's own app server lists (`model/list`), the default first, and
    /// whether Codex is signed in ([`signed_in`]) and when ([`signed_in_at`]). Each model
    /// also says whose road Codex reaches it by ([`Road::access`]).
    pub async fn models(&self) -> Result<Models, Error> {
        let road = road(self.store.root());
        let (models, ()) = self.listed(&road, |_| std::future::ready(())).await?;
        Ok(models)
    }

    /// `capacity`: the models of [`Self::models`], each by OpenAI's own id, and
    /// whether Codex reaches the endpoint of its road ([`Road::endpoint`]), probed once
    /// `codex login status` has said its sign-in, while the app server lists. Codex names no
    /// account here.
    pub async fn capacity(&self) -> Result<Capacity, Error> {
        let road = road(self.store.root());
        let (models, reach) = self
            .listed(&road, |login| {
                steery_driver_common::reach::at(road.endpoint(login), &[])
            })
            .await?;
        Ok(steery_driver_common::capacity::of_models(
            models,
            VENDOR,
            |model| Some(model.to_owned()),
            None,
            reach,
        ))
    }

    /// [`Self::models`] on `road`, and what `then` gives once `codex login status` has said
    /// Codex's sign-in, while the app server lists.
    async fn listed<T, F: Future<Output = T>>(
        &self,
        road: &Road,
        then: impl FnOnce(Option<Login>) -> F,
    ) -> Result<(Models, T), Error> {
        let codex = binary()?;
        let root = self.store.root();
        let ask = tokio::time::timeout(std::time::Duration::from_secs(25), async {
            let mut command = steery_driver_common::program::helper(&codex);
            command.env("CODEX_HOME", root);
            let mut server = AppServer::open(command, false)
                .await
                .map_err(|e| e.to_string())?;
            let listed = list(&mut server).await;
            server.close().await;
            listed
        });
        let (listed, (signed_in, then)) = tokio::join!(ask, async {
            let login = login(&codex, root).await;
            (login.map(|login| login != Login::Out), then(login).await)
        });
        let signed_in_at = match signed_in == Some(true) {
            true => signed_in_at(root).await,
            false => None,
        };
        let mut listed = listed
            .map_err(|_| {
                Error::refused(steery_sdk::refusal::Word::NoAnswer, "Codex did not list its models in time")
            })?
            .map_err(steery_driver_common::outcome::failed)?;
        for model in &mut listed {
            model.access = road.access(&model.model);
        }
        let mut watch: Vec<PathBuf> = ["config.toml", "models_cache.json"]
            .iter()
            .map(|name| root.join(name))
            .chain(CREDENTIALS.iter().map(|file| root.join(file)))
            .collect();
        watch.extend(
            ["/etc/codex/config.toml", "/etc/codex/managed_config.toml"].map(PathBuf::from),
        );
        Ok((
            Models {
                models: listed,
                unlisted: None,
                watch,
                signed_in,
                signed_in_at,
            },
            then,
        ))
    }
}

/// The files in Codex's home a login writes: `auth.json` (`cli_auth_credentials_store =
/// "file"`, its default), and its encrypted store (`"keyring"` with the feature
/// `secret_auth_storage`; codex-rs `secrets/src/local.rs`).
const CREDENTIALS: [&str; 2] = ["auth.json", "secrets/codex_auth.age"];

/// Where Codex sends its models' turns here ([`road`]).
enum Road {
    /// The same road for every model, at an address the driver does not know.
    Fixed(Option<Access>),
    /// OpenAI's own service, at the address of Codex's sign-in; with a ChatGPT sign-in,
    /// `chatgpt_base_url` where `config.toml` names one.
    OpenAi { chatgpt: Option<String> },
    /// A local server of the person's own (`oss`, `ollama`, `lmstudio`), at its default address.
    Local(&'static str),
    /// An address, whose road hangs on the model.
    At(String),
}

impl Road {
    /// Whose road Codex reaches `model` by: OpenAI's own for [`Road::OpenAi`]; whose an
    /// address is ([`steery_driver_common::access::at`]: Azure's is another company's, a
    /// company's gateway its own).
    fn access(&self, model: &str) -> Option<Access> {
        use steery_driver_common::access::{at, google_made};
        match self {
            Road::Fixed(access) => *access,
            Road::OpenAi { .. } => Some(Access::Maker),
            Road::Local(_) => Some(Access::Configured),
            Road::At(url) => at(url, google_made(model)),
        }
    }

    /// The endpoint Codex's turns go to, signed in as `login` says: an address's; for
    /// OpenAI's own service, ChatGPT's backend with a ChatGPT sign-in and OpenAI's API with
    /// an API key, as Codex's own defaults are. None where neither tells it.
    fn endpoint(&self, login: Option<Login>) -> Option<steery_driver_common::access::Endpoint> {
        let address = match (self, login) {
            (Road::At(url), _) => url.as_str(),
            (Road::Local(address), _) => *address,
            (Road::OpenAi { chatgpt }, Some(Login::ChatGpt)) => {
                chatgpt.as_deref().unwrap_or("https://chatgpt.com")
            }
            (Road::OpenAi { .. }, Some(Login::ApiKey)) => "https://api.openai.com",
            _ => return None,
        };
        steery_driver_common::access::endpoint(address)
    }
}

/// Where Codex sends its models' turns here, as its `config.toml` in `root` says it: the
/// `model_provider` of its active `profile`, else its own, else `openai`. A provider the
/// person defined (`[model_providers.<id>]`) at its `base_url`; `openai` at
/// `OPENAI_BASE_URL` where that gives it another address, else OpenAI's own service; a local
/// server (`oss` and `ollama` at `http://localhost:11434`, `lmstudio` at
/// `http://localhost:1234`) the person's own. No road where `config.toml` is there but
/// unreadable, or names a provider it does not define or one with no address.
fn road(root: &Path) -> Road {
    let config = match std::fs::read_to_string(root.join("config.toml")) {
        Ok(text) => text.parse::<toml::Table>().ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(toml::Table::new()),
        Err(_) => None,
    };
    let road = |config: &toml::Table| {
        let Some(provider) = config
            .get("profile")
            .and_then(|profile| config.get("profiles")?.get(profile.as_str()?))
            .and_then(|profile| profile.get("model_provider"))
            .or_else(|| config.get("model_provider"))
            .map_or(Some("openai"), toml::Value::as_str)
        else {
            return Road::Fixed(None);
        };
        if let Some(defined) = config
            .get("model_providers")
            .and_then(|providers| providers.get(provider))
        {
            return match defined.get("base_url").and_then(toml::Value::as_str) {
                Some(url) => Road::At(url.to_owned()),
                None => Road::Fixed(None),
            };
        }
        match provider {
            "openai" => match std::env::var("OPENAI_BASE_URL") {
                Ok(url) if !url.trim().is_empty() => Road::At(url),
                _ => Road::OpenAi {
                    chatgpt: config
                        .get("chatgpt_base_url")
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned),
                },
            },
            "oss" | "ollama" => Road::Local("http://localhost:11434"),
            "lmstudio" => Road::Local("http://localhost:1234"),
            _ => Road::Fixed(None),
        }
    };
    config.as_ref().map_or(Road::Fixed(None), road)
}

/// When Codex last wrote its login's credentials in its home `root`: the latest of
/// [`CREDENTIALS`] changing and, on macOS, the `mdat` of its keychain item (`"keyring"` or
/// `"auto"`). Codex names that item service `Codex Auth`, account `cli|` and the first 16 hex
/// digits of the SHA-256 of `root`'s canonical path (codex-rs `login/src/auth/storage.rs`,
/// `compute_store_key`).
async fn signed_in_at(root: &Path) -> Option<u64> {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    use steery_driver_common::credentials;
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut account = "cli|".to_owned();
    for byte in &Sha256::digest(canonical.to_string_lossy().as_bytes())[..8] {
        let _ = write!(account, "{byte:02x}");
    }
    let files = CREDENTIALS
        .iter()
        .filter_map(|file| credentials::file_written(&root.join(file)))
        .max();
    let keychain = credentials::keychain_written("Codex Auth", Some(&account)).await;
    files.max(keychain)
}

/// Whether Codex is signed in here, as `codex login status` says it: exit 0 signed in; exit
/// 1 with the line `Not logged in` (on standard error) not. None, with why written to
/// standard error, the program's log (`Models` has no field for a reason): it did not start
/// or end within [`steery_driver_common::program::PROBE`] (it is killed then); it failed
/// otherwise (exit 1 also reports a `config.toml` it cannot read: its own line is what is
/// logged); or `config.toml` names a `model_provider` of its own, whose key Codex takes from
/// its environment, which `login status` never counts, so its `Not logged in` says nothing
/// of that provider. Run in Codex's home, as `models` is.
pub(crate) async fn signed_in(codex: &Path, root: &Path) -> Option<bool> {
    login(codex, root).await.map(|login| login != Login::Out)
}

/// How Codex is signed in here, as `codex login status` says it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Login {
    /// `Logged in using ChatGPT`.
    ChatGpt,
    /// `Logged in using an API key - sk-…`.
    ApiKey,
    /// Signed in some other way.
    Other,
    /// Not signed in.
    Out,
}

/// [`signed_in`], with how Codex is signed in.
async fn login(codex: &Path, root: &Path) -> Option<Login> {
    let mut command = steery_driver_common::program::helper(codex);
    command.args(["login", "status"]).env("CODEX_HOME", root);
    let answer = match steery_driver_common::program::ask(command).await {
        Ok(answer) => answer,
        Err(why) => {
            eprintln!("codex login status: {why}, so nothing is claimed of its sign-in");
            return None;
        }
    };
    match (answer.code, answer.said.as_str()) {
        (Some(0), _) => {
            let said = |words: &str| answer.stderr.lines().any(|line| line.trim().starts_with(words));
            Some(if said("Logged in using ChatGPT") {
                Login::ChatGpt
            } else if said("Logged in using an API key") {
                Login::ApiKey
            } else {
                Login::Other
            })
        }
        (Some(1), "Not logged in") => {
            let provider = std::fs::read_to_string(root.join("config.toml"))
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .and_then(|config| config.get("model_provider")?.as_str().map(str::to_owned));
            match provider.filter(|name| name != "openai") {
                Some(name) => {
                    eprintln!(
                        "codex login status: not logged in, but config.toml names the model \
                         provider `{name}`, which may need no login, so nothing is claimed of \
                         its sign-in"
                    );
                    None
                }
                None => Some(Login::Out),
            }
        }
        (code, said) => {
            eprintln!(
                "codex login status: exit {}{}, so nothing is claimed of its sign-in",
                code.map_or("by signal".to_owned(), |code| code.to_string()),
                if said.is_empty() {
                    String::new()
                } else {
                    format!(" (it said: {said})")
                }
            );
            None
        }
    }
}

/// Every model an app server lists, page by page, the default first.
pub(crate) async fn list(server: &mut AppServer) -> Result<Vec<Model>, String> {
    list_inner(server, None).await
}

/// Every model an app server lists, bounded per RPC page by `within`, the default first.
pub(crate) async fn list_within(
    server: &mut AppServer,
    within: std::time::Duration,
) -> Result<Vec<Model>, String> {
    list_inner(server, Some(within)).await
}

async fn list_inner(
    server: &mut AppServer,
    within: Option<std::time::Duration>,
) -> Result<Vec<Model>, String> {
    let mut models = Vec::new();
    let mut cursors = std::collections::HashSet::new();
    let mut params = json!({});
    loop {
        let page = match within {
            Some(limit) => server.call_within("model/list", params, limit).await,
            None => server.call("model/list", params).await,
        }
        .map_err(|e| e.to_string())?;
        let (listed, next) = page_of(&page)?;
        models.extend(listed);
        let Some(cursor) = next else { break };
        if !cursors.insert(cursor.clone()) {
            return Err("Codex repeated a model cursor".into());
        }
        params = json!({"cursor": cursor});
    }
    models.sort_by_key(|(default, _)| !*default);
    Ok(models.into_iter().map(|(_, model)| model).collect())
}

/// Validate a picked model and reasoning effort against Codex's `model/list`, returning the
/// canonical refusal word and plain reason on rejection.
pub(crate) fn offered_selection(
    listed: &[Model],
    picked_model: Option<&str>,
    picked_thinking: Option<&str>,
    effective_model: &str,
) -> Result<(), (&'static str, String)> {
    if let Some(m) = picked_model
        && m.trim().is_empty()
    {
        return Err((
            steery_sdk::refusal::MODEL_MISSING,
            format!("Codex does not list {m} here"),
        ));
    }
    let offer = listed.iter().find(|offer| offer.model == effective_model);
    if picked_model.is_some() && offer.is_none() {
        return Err((
            steery_sdk::refusal::MODEL_MISSING,
            format!("Codex does not list {effective_model} here"),
        ));
    }
    if let Some(thinking) = picked_thinking {
        if thinking.trim().is_empty() {
            return Err((
                steery_sdk::refusal::SELECTION_UNSUPPORTED,
                format!("{effective_model} does not take the effort {thinking}"),
            ));
        }
        if let Some(offer) = offer
            && !offer.thinking.is_empty()
            && !offer.thinking.iter().any(|level| level == thinking)
        {
            return Err((
                steery_sdk::refusal::SELECTION_UNSUPPORTED,
                format!("{effective_model} does not take the effort {thinking}"),
            ));
        }
    }
    Ok(())
}

/// Whether Codex's list offers `pick`: its model, where it names one, listed, and its
/// effort among the efforts of `model` (the model the pick's turn runs on), where that
/// model lists any.
fn offered(listed: &[Model], pick: &Pick, model: &str) -> Result<(), Error> {
    offered_selection(listed, pick.model.as_deref(), pick.thinking.as_deref(), model).map_err(
        |(word, why)| {
            let refusal = match word {
                steery_sdk::refusal::MODEL_MISSING => steery_sdk::refusal::Word::ModelMissing,
                _ => steery_sdk::refusal::Word::SelectionUnsupported,
            };
            Error::refused(refusal, why)
        },
    )
}

/// A `model/list` page: the models it shows, whether each is the default, and its next
/// cursor.
/// One page of models, each with whether it is the default, and the next page's cursor.
type Page = (Vec<(bool, Model)>, Option<String>);

fn page_of(result: &Value) -> Result<Page, String> {
    let data = result
        .get("data")
        .and_then(Value::as_array)
        .ok_or("Codex's model/list has no data")?;
    let next = match result.get("nextCursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(cursor)) if !cursor.is_empty() => Some(cursor.clone()),
        _ => return Err("Codex's model/list has an invalid cursor".into()),
    };
    let mut models = Vec::new();
    for model in data {
        let model = model
            .as_object()
            .ok_or("Codex's model/list has an invalid model")?;
        if model.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let name = model
            .get("model")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or("Codex's model/list has an unnamed model")?
            .to_owned();
        let label = model
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|label| *label != name)
            .map(str::to_owned);
        let thinking = match model.get("supportedReasoningEfforts") {
            None => Vec::new(),
            Some(Value::Array(efforts)) => efforts
                .iter()
                .map(|effort| {
                    effort
                        .get("reasoningEffort")
                        .and_then(Value::as_str)
                        .filter(|level| !level.is_empty())
                        .map(str::to_owned)
                        .ok_or("Codex's model/list has an invalid reasoning effort")
                })
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err("Codex's model/list has invalid reasoning efforts".into()),
        };
        let default = model.get("isDefault").and_then(Value::as_bool) == Some(true);
        models.push((
            default,
            Model {
                provider: None,
                model: name,
                label,
                thinking,
                cost: None,
                runs: Vec::new(),
                access: None,
            },
        ));
    }
    Ok((models, next))
}

/// The vendor of Codex's own model ids, OpenAI.
pub const VENDOR: &str = "openai";

/// What a failed turn ran on, by `failure`, what the app server said the thread ran on: its
/// model, served by OpenAI only where its provider is OpenAI's own (`openai`), not a provider
/// that a person configured.
pub fn spent(failure: Option<&Failure>) -> steery_driver_common::outcome::Spent {
    steery_driver_common::outcome::Spent {
        vendor: failure
            .and_then(|failure| failure.provider.as_deref())
            .filter(|provider| *provider == VENDOR)
            .map(str::to_owned),
        vendor_model: failure.and_then(|failure| failure.model.clone()),
        bucket: None,
    }
}

/// `turn/read`: one line of a turn's output, as the turn mode writes it — every message
/// of the app server on standard output, and its refusal on standard error — and the
/// events and title it says of the thread ([`crate::lines`]).
pub fn turn_line(read: TurnRead) -> TurnLine {
    match read.stream {
        Stream::Stderr => TurnLine {
            refused: (!read.line.trim().is_empty()).then(|| refused(&read.line).to_owned()),
            ..TurnLine::default()
        },
        Stream::Stdout => {
            let Ok(line) = serde_json::from_str::<Value>(&read.line) else {
                return TurnLine::default();
            };
            let (events, title) = crate::lines::said(&read.turn, &line);
            let named = line
                .pointer("/result/thread/id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // The thread is named (its `thread/start` or `thread/resume` answer) before
            // `turn/start` hands it the words: until their `userMessage` shows, not taken.
            let took = read.delivery.as_deref().and_then(|delivery| {
                if took(&line, delivery) {
                    Some(true)
                } else {
                    named.is_some().then_some(false)
                }
            });
            TurnLine {
                named,
                took,
                ended: ended(&line),
                refused: class_of(&line).map(str::to_owned),
                events,
                title,
                ..TurnLine::default()
            }
        }
    }
}

/// Whether a line is the person input carrying the delivery marker, as the app server
/// says it took it (`item/started` of a `userMessage`).
fn took(line: &Value, delivery: &str) -> bool {
    let marker = format!("{DELIVERED}{delivery}");
    matches!(
        line.get("method").and_then(Value::as_str),
        Some("item/started" | "item/completed")
    ) && line.pointer("/params/item/type").and_then(Value::as_str) == Some("userMessage")
        && line
            .pointer("/params/item/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .any(|text| marked(text, &marker))
}

/// The runtime's word for a failed turn's class, said so a turn that ends before it names a
/// conversation still carries it: `signed-out`, `limited` or `model-missing`, by the app
/// server's own error info (`codexErrorInfo`, its HTTP status), never its wording. Codex
/// knows which models an account may use only when it asks for one: a model its own list
/// names can still be one the account does not get (`modelNotFound`, 0.166.0: "The
/// 'gpt-nope-9' model is not supported when using Codex with a ChatGPT account").
fn class_of(line: &Value) -> Option<&'static str> {
    if line.get("method").and_then(Value::as_str) != Some("turn/completed") {
        return None;
    }
    let turn = line.pointer("/params/turn")?;
    if turn.get("status").and_then(Value::as_str) != Some("failed") {
        return None;
    }
    let error = turn.get("error")?;
    let info = error
        .get("codexErrorInfo")
        .or_else(|| error.get("codex_error_info"));
    if info
        .and_then(Value::as_str)
        .is_some_and(|code| matches!(code, "modelNotFound" | "model_not_found"))
    {
        return Some(refusal::MODEL_MISSING);
    }
    match crate::events::failure_of(error).kind {
        FailureKind::SignIn => Some("signed-out"),
        FailureKind::RateLimit => Some("limited"),
        _ => None,
    }
}

/// `turn/completed` is how each turn ends: `completed`, `failed` with the error the app
/// server gave, or `interrupted`.
fn ended(line: &Value) -> Option<Ended> {
    if line.get("method").and_then(Value::as_str) != Some("turn/completed") {
        return None;
    }
    let turn = line.pointer("/params/turn")?;
    Some(match turn.get("status").and_then(Value::as_str)? {
        "completed" => steery_driver_common::outcome::ended(TurnState::Finished, None),
        "failed" => steery_driver_common::outcome::ended(TurnState::Failed, turn
            .pointer("/error/message")
            .and_then(Value::as_str)
            .map(crate::events::one_line)),
        "interrupted" => steery_driver_common::outcome::ended(TurnState::Interrupted, None),
        _ => return None,
    })
}

/// The refusal word a turn's line of standard error means: the app server refusing a
/// resume beside a live writer, a thread/rollout it cannot find or read, or anything else.
pub(crate) fn refused(said: &str) -> &'static str {
    let lower = said.to_ascii_lowercase();
    if lower.contains("active writer") {
        refusal::BUSY
    } else if lower.contains("model not found") || lower.contains("model_not_found") {
        refusal::MODEL_MISSING
    } else if lower.contains("not found")
        || lower.contains("no rollout")
        || lower.contains("no such session")
        || lower.contains("failed to read session")
        || lower.contains("failed to load session")
        || lower.contains("invalid paginated history lineage")
        || lower.contains("does not exist")
    {
        refusal::GONE
    } else {
        refusal::UNCLASSIFIED
    }
}

/// Refusal word for kept-door RPC failures: preserves canonical missing-backing (`gone`),
/// `harness-busy`, and `model-missing` classifications while falling back to `start-failed`.
pub(crate) fn door_refusal(said: &str) -> &'static str {
    match refused(said) {
        refusal::UNCLASSIFIED => refusal::START_FAILED,
        other => other,
    }
}

/// `reader`: `codex exec --json --ephemeral` with every way out taken away: `--disable`
/// for each tool by name, every MCP server turned off, `--ignore-rules`, and a `read-only`
/// sandbox; asked on standard input. With `tools: read` the shell stays, under the
/// `read-only` sandbox, which is how Codex reads files. `config.toml` is kept: it holds
/// the person's provider and model, and dropping it sends Codex to an API key a person
/// signed in through ChatGPT never set. The instructions go in as
/// `developer_instructions`, the thinking level as `model_reasoning_effort`. Codex refuses
/// a feature it does not know, so only those its own `codex features list` names are
/// taken away.
pub async fn reader(reader: Reader) -> Result<ReaderPlan, Error> {
    let codex = binary()?;
    let known = features(&codex).await?;
    let off: Vec<&str> = taken(reader.tools, &known).collect();
    let servers = servers(&codex, &reader.cwd, &off).await?;
    planned(&codex, &known, &servers, reader)
}

/// [`reader`]'s plan for the Codex at `codex`, which knows the features `known` and
/// reaches the MCP servers `servers` from the reader's folder.
fn planned(
    codex: &Path,
    known: &[String],
    servers: &[String],
    reader: Reader,
) -> Result<ReaderPlan, Error> {
    let mut argv = vec![
        codex.to_string_lossy().into_owned(),
        "exec".into(),
        "--json".into(),
        "--ephemeral".into(),
        "--ignore-rules".into(),
        "--skip-git-repo-check".into(),
        "--color".into(),
        "never".into(),
        "--sandbox".into(),
        "read-only".into(),
    ];
    for server in servers {
        argv.push("-c".into());
        argv.push(format!("mcp_servers.{server}.enabled=false"));
    }
    for feature in taken(reader.tools, known) {
        argv.push("--disable".into());
        argv.push(feature.into());
    }
    if let Some(system) = &reader.system {
        argv.push("-c".into());
        argv.push(format!(
            "developer_instructions={}",
            serde_json::to_string(system).map_err(|e| Error::invalid(e.to_string()))?
        ));
    }
    if let Some(model) = reader.model.as_deref().filter(|model| !model.is_empty()) {
        argv.push("--model".into());
        argv.push(model.into());
    }
    if let Some(effort) = &reader.thinking {
        argv.push("-c".into());
        argv.push(format!(
            "model_reasoning_effort={}",
            serde_json::to_string(effort).map_err(|e| Error::invalid(e.to_string()))?
        ));
    }
    argv.push("-".into());
    Ok(ReaderPlan {
        argv,
        env: BTreeMap::new(),
        cwd: reader.cwd,
        stdin: Stdin::Words,
        files: Vec::new(),
        read: ReadAs::Events,
    })
}

/// The features a reader with `tools` takes away, of those this Codex knows.
fn taken(tools: ReaderTools, known: &[String]) -> impl Iterator<Item = &'static str> + '_ {
    let taken = match tools {
        ReaderTools::None => TAKEN,
        ReaderTools::Read => LOOK_TAKEN,
    };
    taken
        .iter()
        .copied()
        .filter(|feature| known.iter().any(|known| known == feature))
}

pub(crate) fn server_name(name: &str) -> Result<(), Error> {
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return Err(steery_driver_common::outcome::unclassified(format!(
            "the driver cannot isolate Codex's MCP server {name:?}"
        )));
    }
    Ok(())
}

/// The MCP servers the read would reach from `cwd` with the features `off` taken away, as
/// `codex mcp list --json` names them: each is turned off for the read, since
/// `-c mcp_servers={}` merges into them rather than replacing them (Codex 0.163). Listed
/// without `off`, it would name a plugin's servers, which `--disable plugins` already
/// drops, and whose override alone is no server (`invalid transport`). A name a dotted
/// override cannot spell is refused.
async fn servers(codex: &Path, cwd: &Path, off: &[&str]) -> Result<Vec<String>, Error> {
    let listed = crate::mcp::listed(codex, None, cwd, off).await?;
    let mut names = Vec::new();
    for server in &listed {
        let name = server
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        server_name(name)?;
        names.push(name.to_owned());
    }
    Ok(names)
}

/// The features this Codex knows, as `codex features list` names them, one per line.
async fn features(codex: &Path) -> Result<Vec<String>, Error> {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        steery_driver_common::program::helper(codex)
            .args(["features", "list"])
            .stdout(steery_sdk::start::Stdio::piped())
            .output_async(),
    )
    .await
    .map_err(|_| {
        Error::refused(steery_sdk::refusal::Word::NoAnswer, "`codex features list` did not answer in time")
    })?
    .map_err(|e| Error::refused(steery_sdk::refusal::Word::NoBinary, format!("codex did not start: {e}")))?;
    if !output.status.success() {
        return Err(steery_driver_common::outcome::unclassified("`codex features list` failed"));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect())
}

/// `reader/read`: the last `agent_message` item of `codex exec --json`'s events. Lines
/// that are not JSON and events of other kinds are stepped over.
pub fn reader_read(read: ReaderRead) -> Result<Text, Error> {
    let mut said = None;
    let mut failed = None;
    for line in read.output.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) == Some("turn.failed") {
            failed = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(crate::events::one_line);
        }
        let item = event.get("item").unwrap_or(&Value::Null);
        if item.get("type").and_then(Value::as_str) != Some("agent_message") {
            continue;
        }
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            said = Some(text.to_owned());
        }
    }
    said.map(|text| Text { text }).ok_or_else(|| {
        Error::refused(steery_sdk::refusal::Word::NoAnswer, failed.unwrap_or_else(|| "the reader gave no text that is an answer".into()))
    })
}

/// Every Codex feature a bare turn takes away: each tool but the shell, plugins and apps
/// with their MCP servers, and memories and skill search. `hooks` stay: Steery's are among
/// them.
const BARE_TAKEN: &[&str] = &[
    "apply_patch_freeform",
    "view_image",
    "image_generation",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "plugins",
    "remote_plugin",
    "apps",
    "web_search_request",
    "standalone_web_search",
    "multi_agent",
    "goals",
    "sleep_tool",
    "memories",
    "skill_search",
    "skill_mcp_dependency_install",
    "tool_suggest",
];

/// The configuration a bare turn (`start`'s `bare`) opens its thread with, as dotted keys
/// the way `-c` takes them, in `cwd`: no project `AGENTS.md` (`project_doc_max_bytes`;
/// Codex 0.159 still reads `$CODEX_HOME/AGENTS.md`, which no setting turns off), no
/// skills or their instructions, no web search, each feature
/// of [`BARE_TAKEN`] this Codex knows taken away, every MCP server it would reach turned
/// off ([`servers`]), and the network kept for `steery` in a `workspace-write` sandbox.
pub(crate) async fn bare_config(
    codex: &Path,
    cwd: &Path,
    tools: BareTools,
) -> Result<Value, Error> {
    let known = features(codex).await?;
    let list = match tools {
        BareTools::Shell => BARE_TAKEN,
        BareTools::None => TAKEN,
    };
    let off: Vec<&str> = list
        .iter()
        .copied()
        .filter(|feature| known.iter().any(|known| known == feature))
        .collect();
    let mut config = serde_json::Map::from_iter([
        ("project_doc_max_bytes".to_owned(), Value::from(0)),
        ("developer_instructions".to_owned(), Value::from("")),
        ("skills.bundled.enabled".to_owned(), Value::from(false)),
        ("skills.include_instructions".to_owned(), Value::from(false)),
        ("web_search".to_owned(), Value::from("disabled")),
    ]);
    if tools == BareTools::Shell {
        config.insert(
            "sandbox_workspace_write.network_access".to_owned(),
            Value::from(true),
        );
    }
    for server in servers(codex, cwd, &off).await? {
        config.insert(format!("mcp_servers.{server}.enabled"), Value::from(false));
    }
    for feature in off {
        config.insert(format!("features.{feature}"), Value::from(false));
    }
    Ok(Value::Object(config))
}

/// Every Codex feature that would let captured text reach this machine or the network.
const TAKEN: &[&str] = &[
    "shell_tool",
    "unified_exec",
    "apply_patch_freeform",
    "view_image",
    "image_generation",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "plugins",
    "remote_plugin",
    "apps",
    "web_search_request",
    "standalone_web_search",
    "hooks",
    "multi_agent",
    "goals",
    "sleep_tool",
];

/// Every feature a look takes away: all the reader's but the shell, which is how Codex
/// reads a file.
const LOOK_TAKEN: &[&str] = &[
    "hooks",
    "multi_agent",
    "goals",
    "image_generation",
    "browser_use",
    "browser_use_external",
    "computer_use",
    "in_app_browser",
    "plugins",
    "remote_plugin",
    "apps",
    "web_search_request",
    "standalone_web_search",
    "sleep_tool",
];

/// One literal POSIX shell word.
use steery_driver_common::program::shell_quote as quoted;

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::harness::{Count, Event, Voice};

    fn line(stream: Stream, line: &str, delivery: Option<&str>) -> TurnLine {
        turn_line(TurnRead {
            turn: "t".into(),
            stream,
            line: line.into(),
            delivery: delivery.map(str::to_owned),
        })
    }

    /// A turn's lines: the response that opened the thread names it, words not yet taken,
    /// the person input carrying the marker is the words taken, `turn/completed` ends it,
    /// and a refusal on standard error says which.
    #[test]
    fn a_turn_s_lines_say_what_happened() {
        let opening = r#"{"id":1,"result":{"thread":{"id":"01a1"}}}"#;
        let opened = line(Stream::Stdout, opening, None);
        assert_eq!(opened.named.as_deref(), Some("01a1"));
        assert_eq!(opened.took, None, "no delivery, nothing of took");
        let opened = line(Stream::Stdout, opening, Some("d1"));
        assert_eq!(opened.named.as_deref(), Some("01a1"));
        assert_eq!(opened.took, Some(false), "named before the words are taken");
        let item = r#"{"method":"item/started","params":{"item":{"type":"userMessage","content":[{"type":"text","text":"go steery-delivery:d1"}]}}}"#;
        assert_eq!(line(Stream::Stdout, item, Some("d1")).took, Some(true));
        assert_eq!(line(Stream::Stdout, item, Some("d")).took, None);
        let failed = r#"{"method":"turn/completed","params":{"threadId":"01a1","turn":{"id":"u","status":"failed","error":{"message":"unexpected status 401 Unauthorized"}}}}"#;
        assert_eq!(
            line(Stream::Stdout, failed, None).ended,
            Some(steery_driver_common::outcome::ended(
                TurnState::Failed,
                Some("unexpected status 401 Unauthorized".into())
            ))
        );
        assert_eq!(
            line(Stream::Stdout, failed, None).refused,
            None,
            "wording is no class"
        );
        let classed = |info: &str| {
            let failed = format!(
                r#"{{"method":"turn/completed","params":{{"turn":{{"id":"u","status":"failed","error":{{"message":"x","codexErrorInfo":{info}}}}}}}}}"#
            );
            line(Stream::Stdout, &failed, None).refused
        };
        assert_eq!(classed(r#""unauthorized""#).as_deref(), Some("signed-out"));
        assert_eq!(
            classed(r#"{"httpConnectionFailed":{"httpStatusCode":429}}"#).as_deref(),
            Some("limited")
        );
        assert_eq!(
            classed(r#""usageLimitExceeded""#).as_deref(),
            Some("limited")
        );
        assert_eq!(classed(r#""other""#), None);
        let done =
            r#"{"method":"turn/completed","params":{"turn":{"id":"u","status":"completed"}}}"#;
        assert_eq!(
            line(Stream::Stdout, done, None).ended.map(|e| e.state),
            Some(TurnState::Finished)
        );
        let status = |status: &str| {
            let completed = json!({"method": "turn/completed", "params": {"threadId": "01a1", "turn": {"id": "u", "status": status}}});
            line(Stream::Stdout, &completed.to_string(), None)
                .ended
                .map(|e| e.state)
        };
        assert_eq!(status("interrupted"), Some(TurnState::Interrupted));
        assert_eq!(status("inProgress"), None);
        let started = line(
            Stream::Stdout,
            r#"{"id":4,"result":{"turn":{"id":"u"}}}"#,
            None,
        );
        assert_eq!(started.named, None, "a turn's response names no thread");
        let retrying = line(
            Stream::Stdout,
            r#"{"method":"error","params":{"willRetry":false}}"#,
            None,
        );
        assert_eq!(retrying.ended, None, "only turn/completed ends a turn");
        assert_eq!(
            line(
                Stream::Stderr,
                "thread/resume: thread already has an active writer",
                None
            )
            .refused
            .as_deref(),
            Some(refusal::BUSY)
        );
        assert_eq!(
            line(Stream::Stderr, "thread/resume: no rollout found", None)
                .refused
                .as_deref(),
            Some(refusal::GONE)
        );
        assert_eq!(
            line(
                Stream::Stderr,
                "thread/turns/list: invalid paginated history lineage for thr-1",
                None
            )
            .refused
            .as_deref(),
            Some(refusal::GONE)
        );
        assert_eq!(
            door_refusal("thread/resume: no rollout found"),
            refusal::GONE
        );
        assert_eq!(
            door_refusal("thread/resume: thread already has an active writer"),
            refusal::BUSY
        );
        assert_eq!(door_refusal("codex app-server timed out"), refusal::START_FAILED);
        assert_eq!(line(Stream::Stdout, "not json", None), TurnLine::default());

        // Codex 0.163's own lines, cut down: each event under the id its rollout gives the
        // same fact (turn id, item id, call_id, the total's numbers), a person's words none.
        let said = |text: &str| line(Stream::Stdout, text, None);
        said(
            r#"{"id":2,"result":{"thread":{"id":"01a158a8"},"model":"claude-haiku-4-5","modelProvider":"cpa-gui","reasoningEffort":"ultra"}}"#,
        );
        let began = said(
            r#"{"method":"turn/started","params":{"threadId":"01a158a8","turn":{"id":"01a158a8-03de","status":"inProgress"}},"emittedAtMs":1792488768669}"#,
        );
        assert_eq!(
            began.events,
            vec![
                Event::TurnBegan {
                    at: 1792488768669,
                    turn: Some("01a158a8-03de".into())
                },
                Event::Model {
                    at: 1792488768669,
                    model: "claude-haiku-4-5".into(),
                    provider: Some("cpa-gui".into()),
                    thinking: Some("ultra".into())
                }
            ]
        );
        let person = said(
            r#"{"method":"item/completed","params":{"item":{"type":"userMessage","id":"01a158a8-094a","content":[{"type":"text","text":"Run cat a.txt"}]}},"emittedAtMs":1792488769905}"#,
        );
        assert!(
            person.events.is_empty(),
            "the rollout names a person's words otherwise"
        );
        let thought = said(
            r#"{"method":"item/completed","params":{"item":{"type":"reasoning","id":"rs_msg_011CgDFw_0","summary":["Run it."],"content":[]}},"emittedAtMs":1792488775769}"#,
        );
        assert!(
            matches!(thought.events.as_slice(), [Event::Words { id, voice: Voice::Thought, text, .. }] if id == "rs_msg_011CgDFw_0" && text == "Run it.")
        );
        let call = said(
            r#"{"method":"item/started","params":{"item":{"type":"commandExecution","id":"toolu_0124","command":"/bin/zsh -lc 'cat a.txt'","source":"unifiedExecStartup","status":"inProgress"}},"emittedAtMs":1792488775950}"#,
        );
        assert!(
            matches!(call.events.as_slice(), [Event::CallBegan { call, .. }] if call.id == "toolu_0124" && call.tool == "exec_command" && call.input == json!({"cmd": "cat a.txt"}))
        );
        let back = said(
            r#"{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"toolu_0124","command":"/bin/zsh -lc 'cat a.txt'","source":"unifiedExecStartup","status":"completed","aggregatedOutput":"hello\n","exitCode":0}},"emittedAtMs":1792488776399}"#,
        );
        assert!(
            matches!(back.events.as_slice(), [Event::CallEnded { id, ok: true, chars: 6, .. }, Event::Words { id: out, voice: Voice::Tool, .. }] if id == "toolu_0124" && out == "toolu_0124:out")
        );
        let spent = said(
            r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"totalTokens":196086,"inputTokens":195948,"cachedInputTokens":0,"outputTokens":138,"reasoningOutputTokens":65},"last":{"totalTokens":196086},"modelContextWindow":258400}},"emittedAtMs":1792488776483}"#,
        );
        assert!(
            matches!(spent.events.as_slice(), [Event::Tokens { count: Count::Total, input: 195948, output: 138, reasoning: 65, model: Some(model), .. }] if model == "claude-haiku-4-5")
        );
        let named = said(
            r#"{"method":"thread/name/updated","params":{"threadId":"01a158a8","threadName":"Read a.txt"}}"#,
        );
        assert_eq!(named.title.as_deref(), Some("Read a.txt"));

        // A turn asking for another model and thinking (Codex 0.166) says them as its
        // settings before it begins: what it runs on from then, its tokens' model too.
        let asked = said(
            r#"{"method":"thread/settings/updated","params":{"threadId":"01a158a8","threadSettings":{"model":"gpt-5.6-terra","modelProvider":"openai","effort":"high"}},"emittedAtMs":1792488780000}"#,
        );
        assert_eq!(
            asked.events,
            vec![Event::Model {
                at: 1792488780000,
                model: "gpt-5.6-terra".into(),
                provider: Some("openai".into()),
                thinking: Some("high".into())
            }]
        );
        let again = said(
            r#"{"method":"turn/started","params":{"threadId":"01a158a8","turn":{"id":"01a158a8-04ef","status":"inProgress"}},"emittedAtMs":1792488780001}"#,
        );
        assert!(
            matches!(again.events.as_slice(), [Event::TurnBegan { .. }]),
            "what it runs on is said once"
        );
        let spent = said(
            r#"{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"total":{"totalTokens":220000,"inputTokens":219800,"cachedInputTokens":0,"outputTokens":200,"reasoningOutputTokens":80},"last":{"totalTokens":24000},"modelContextWindow":258400}},"emittedAtMs":1792488781000}"#,
        );
        assert!(
            matches!(spent.events.as_slice(), [Event::Tokens { model: Some(model), .. }] if model == "gpt-5.6-terra")
        );
        let plain = said(
            r#"{"method":"thread/settings/updated","params":{"threadId":"01a158a8","threadSettings":{"model":"gpt-5.6-terra","modelProvider":"openai","effort":null}},"emittedAtMs":1792488782000}"#,
        );
        assert!(
            matches!(
                plain.events.as_slice(),
                [Event::Model { thinking: None, .. }]
            ),
            "an effort of null is the model's default"
        );
    }

    fn asked(tools: ReaderTools, model: Option<&str>) -> Reader {
        Reader {
            system: Some("you read".into()),
            model: model.map(str::to_owned),
            thinking: None,
            tools,
            cwd: PathBuf::from("/tmp/steery-read"),
            asked: "q".into(),
        }
    }

    fn known() -> Vec<String> {
        TAKEN
            .iter()
            .chain(LOOK_TAKEN)
            .map(|f| (*f).to_owned())
            .collect()
    }

    /// Codex keeps its own `config.toml` — that is where the provider a person signed in
    /// to lives — loses every tool and MCP server, reads only, keeps no session, and is
    /// asked on standard input; no model named asks for its own.
    #[test]
    fn codex_keeps_its_sign_in_and_loses_its_tools() {
        let servers = vec!["steery".to_owned()];
        let plan = planned(
            Path::new("/bin/codex"),
            &known(),
            &servers,
            asked(ReaderTools::None, None),
        )
        .unwrap();
        let argv = &plan.argv;
        assert_eq!(argv[1], "exec");
        for expected in ["--json", "--ignore-rules", "--ephemeral", "--sandbox"] {
            assert!(argv.iter().any(|arg| arg == expected), "missing {expected}");
        }
        assert!(
            !argv.iter().any(|arg| arg == "--ignore-user-config"),
            "keeps config.toml"
        );
        let sandbox = argv.iter().position(|arg| arg == "--sandbox").unwrap();
        assert_eq!(argv[sandbox + 1], "read-only");
        assert!(
            argv.iter()
                .any(|arg| arg == "mcp_servers.steery.enabled=false")
        );
        assert!(!argv.iter().any(|arg| arg == "--model"), "its own model");
        assert_eq!((plan.stdin, plan.read), (Stdin::Words, ReadAs::Events));
        assert!(plan.files.is_empty());
        let named = planned(
            Path::new("/bin/codex"),
            &known(),
            &[],
            asked(ReaderTools::None, Some("m")),
        )
        .unwrap();
        let model = named.argv.iter().position(|arg| arg == "--model").unwrap();
        assert_eq!(named.argv[model + 1], "m");
    }

    /// Every feature taken away is passed with its own `--disable`, in pairs; a look keeps
    /// the shell, how Codex reads a file; a feature this Codex does not know is not named.
    #[test]
    fn every_taken_tool_is_named_with_its_own_switch() {
        let disabled = |tools, known: &[String]| {
            let plan = planned(Path::new("/bin/codex"), known, &[], asked(tools, None)).unwrap();
            plan.argv
                .windows(2)
                .filter(|pair| pair[0] == "--disable")
                .map(|pair| pair[1].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(disabled(ReaderTools::None, &known()), TAKEN);
        let look = disabled(ReaderTools::Read, &known());
        assert_eq!(look, LOOK_TAKEN);
        assert!(!look.iter().any(|f| f == "shell_tool"));
        assert_eq!(
            disabled(ReaderTools::None, &["hooks".to_owned()]),
            ["hooks"]
        );
    }

    /// The reader's answer is the last agent message, whatever else `codex exec` prints.
    #[test]
    fn a_reader_s_answer_is_its_last_agent_message() {
        let output = "Reading prompt from stdin...\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"first\"}}\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Fix login\"}}\n{\"type\":\"turn.completed\",\"usage\":{}}\ntokens used: 12\n";
        assert_eq!(
            reader_read(ReaderRead {
                output: output.into()
            })
            .unwrap()
            .text,
            "Fix login"
        );
        assert!(
            reader_read(ReaderRead {
                output: "tokens used: 12".into()
            })
            .is_err()
        );
    }

    /// As Codex lists them: the default first, a hidden one left out, each with the
    /// efforts it takes and a name for a person only where it differs, and whose road its
    /// `config.toml` puts it on: Azure another company's, a profile's gateway the person's
    /// own; a file that does not parse says none.
    #[test]
    fn codex_lists_its_shown_models_default_first() {
        let (mut listed, next) = page_of(&json!({"data": [
            {"model": "gpt-6-sol", "displayName": "gpt-6-sol", "hidden": false, "isDefault": false,
             "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "ultra"}]},
            {"model": "gpt-6-astra", "displayName": "GPT-6 Astra", "isDefault": true,
             "supportedReasoningEfforts": [{"reasoningEffort": "low"}]},
            {"model": "internal", "hidden": true, "supportedReasoningEfforts": []}
        ]})).unwrap();
        assert!(next.is_none());
        listed.sort_by_key(|(default, _)| !*default);
        let listed: Vec<Model> = listed.into_iter().map(|(_, model)| model).collect();
        assert_eq!(
            listed.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            ["gpt-6-astra", "gpt-6-sol"]
        );
        assert_eq!(listed[0].label.as_deref(), Some("GPT-6 Astra"));
        assert_eq!(listed[1].label, None);
        assert_eq!(listed[1].thinking, ["low", "ultra"]);
        let root = std::env::temp_dir().join(format!("codex-access-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let road = |config: &str| {
            std::fs::write(root.join("config.toml"), config).unwrap();
            let road = road(&root);
            listed
                .iter()
                .map(|model| serde_json::to_value(road.access(&model.model)).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            road(
                "model_provider = \"azure\"\n\
                 [model_providers.azure]\n\
                 name = \"Azure\"\n\
                 base_url = \"https://acme.openai.azure.com/openai\"\n"
            ),
            [json!("third_party"), json!("third_party")]
        );
        assert_eq!(
            road(
                "profile = \"work\"\n\
                 [profiles.work]\n\
                 model_provider = \"gateway\"\n\
                 [model_providers.gateway]\n\
                 name = \"Gateway\"\n\
                 base_url = \"https://llm.example.com/v1\"\n"
            ),
            [json!("configured"), json!("configured")]
        );
        assert_eq!(road("model_provider = "), [Value::Null, Value::Null]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn codex_rejects_invalid_model_pages() {
        for page in [
            json!({}),
            json!({"data": [], "nextCursor": 5}),
            json!({"data": [{"displayName": "unnamed"}]}),
            json!({"data": [{"model": "m", "supportedReasoningEfforts": [null]}]}),
        ] {
            assert!(page_of(&page).is_err(), "{page}");
        }
    }

    /// An MCP call the app server says failed, with no result and its error's message, ends
    /// failed with that message; one that returned a result flagged as an error says its text.
    #[test]
    fn a_failed_mcp_item_ends_its_call_failed_with_the_errors_message() {
        let ends = |item: &str| {
            let completed = format!(
                r#"{{"method":"item/completed","params":{{"item":{item}}},"emittedAtMs":1792488776399}}"#
            );
            line(Stream::Stdout, &completed, None)
                .events
                .into_iter()
                .filter_map(|event| match event {
                    Event::CallEnded { id, ok, error, .. } => Some((id, ok, error)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let head = r#""type":"mcpToolCall","id":"m1","server":"steery","tool":"sessions_describe","arguments":{}"#;
        assert_eq!(
            ends(&format!(
                r#"{{{head},"status":"failed","result":null,"error":{{"message":"unknown tool"}}}}"#
            )),
            [("m1".to_owned(), false, Some("unknown tool".to_owned()))]
        );
        assert_eq!(
            ends(&format!(
                r#"{{{head},"status":"completed","result":{{"content":[{{"type":"text","text":"bad input"}}],"isError":true}}}}"#
            )),
            [("m1".to_owned(), false, Some("bad input".to_owned()))]
        );
        assert_eq!(
            ends(&format!(
                r#"{{{head},"status":"completed","result":{{"content":[{{"type":"text","text":"fine"}}]}}}}"#
            )),
            [("m1".to_owned(), true, None)]
        );
    }
}
