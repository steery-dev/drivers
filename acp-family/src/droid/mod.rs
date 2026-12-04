//! Steery's driver for Factory's Droid at observe and drive: it reads Droid's conversations
//! from `~/.factory/sessions/`, plans the entries that set Droid up for Steery, reads its
//! hooks' moments, lists the MCP servers and models that Droid loads, and starts its turns
//! headless ([`drive`]).

mod drive;
mod events;
mod hooks;
mod mcp;
mod models;
mod setup;
mod store;
mod turn;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::Value;
use steery_sdk::wire::{self, harness};
use steery_sdk::{Error, Program, listing, method, result};

use crate::Harness;

/// Droid's executable.
pub(crate) const EXECUTABLE: &str = "droid";

/// The oldest release whose session files, hooks and settings this driver reads.
pub(crate) const MINIMUM: &str = "1.9.0";

const KNOWING: &str = "Your shell's environment holds it: `FACTORY_SESSION_ID`, which is \
already a UUID. It names the conversation that your person is in. Read it with your shell \
tool when you send it, for example `echo $FACTORY_SESSION_ID`. Do not read it from your own \
context. If the variable is empty, describe nothing.";

const TRANSCRIPT: &str = "One JSON record on each line of `<id>.jsonl`: `session_start` \
first (title, folder, and the conversation it forks), then each `message`, which names its \
parent by `parentId`, and an `agent_turn_outcome` after each turn, which names the prompt \
that began it by `turnId`. `<id>.settings.json` beside it holds the model and the tokens \
spent.";

/// The driver: where Droid keeps everything, and the listings it answered, to answer the
/// next with only what changed.
#[derive(Default)]
pub struct Driver {
    place: OnceLock<Place>,
    changes: listing::Changes,
}

/// The person's home, Droid's folder, `~/.factory`, and what was read of its sessions.
pub(crate) struct Place {
    pub home: PathBuf,
    pub root: PathBuf,
    store: store::Store,
}

/// Droid's folder: `~/.factory`, as `droid doctor` reports it (`factoryDir`).
pub(crate) fn root(home: &Path) -> PathBuf {
    home.join(".factory")
}

impl Driver {
    fn place(&self) -> Result<&Place, Error> {
        self.place
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))
    }

    fn info() -> wire::HarnessInfo {
        wire::HarnessInfo {
            levels: vec![wire::Level::Observe, wire::Level::Drive],
            minimum: Some(wire::Minimum {
                release: MINIMUM.into(),
                update: Some(format!("{EXECUTABLE} update")),
            }),
            // A custom model in Droid's settings runs with no Factory account; Factory's own
            // models need one.
            sign_in: Some(format!(
                "run `{EXECUTABLE}` in a terminal and sign in, or set `FACTORY_API_KEY`; a \
                 custom model of your own runs without a Factory account"
            )),
            knowing: KNOWING.into(),
            lines: wire::Lines::Agent,
            hosted: Default::default(),
            transcript: Some(TRANSCRIPT.into()),
            identity: wire::Identity {
                executables: vec![EXECUTABLE.into()],
                package: None,
                session_variable: Some("FACTORY_SESSION_ID".into()),
                call_meta: None,
            },
            setup: wire::SetupFacts {
                skill: wire::SkillAt::Listed,
                cuts_tool_text: false,
                call_bound: None,
            },
            reader: None,
            facts: wire::HarnessFacts {
                by_file: false,
                resumes_in_place: true,
                forks_beside: true,
                keeps: wire::Keeps {
                    model: false,
                    thinking: false,
                },
                door: None,
                checks_idle: false,
                worktrees: false,
                acts: vec![
                    harness::Act::Continue,
                    harness::Act::Fork,
                    harness::Act::New,
                ],
                touches: false,
            },
            hooks: hooks::table(),
            bare: false,
        }
    }
}

impl Program for Driver {
    fn initialize(&self, params: &wire::InitializeParams) -> Result<wire::Initialized, Error> {
        let protocol = steery_driver_common::program::protocol(&params.protocol)
            .ok_or_else(|| Error::invalid(steery_driver_common::program::unspoken()))?;
        let _ = self.place.set(Place {
            home: params.home.clone(),
            root: root(&params.home),
            store: store::Store::new(&root(&params.home)),
        });
        self.changes.picked(protocol);
        Ok(wire::Initialized {
            protocol,
            program: Harness::Droid.program()?,
            harness: Some(Box::new(Self::info())),
            machine: None,
            settings: Vec::new(),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let place = self.place()?;
        match method {
            method::SETUP_PLAN => {
                result(setup::plan(&place.home, &place.root, steery_sdk::params(params)?).await)
            }
            method::SESSIONS_LIST => {
                let asked: harness::List = steery_sdk::params(params)?;
                let after = asked.after.clone();
                result(
                    self.changes.answer(
                        after.as_deref(),
                        steery_driver_common::wire::sanitize_listed(place.store.list(asked)),
                    ),
                )
            }
            method::SESSIONS_LOCATE => result(steery_driver_common::wire::sanitize_located(place.store.locate(steery_sdk::params(params)?)?)),
            method::SESSIONS_READ => result(place.store.read(steery_sdk::params(params)?)?),
            method::HOOK_READ => result(hooks::read(&place.store, steery_sdk::params(params)?)?),
            method::HOOK_ANSWER => result(hooks::answer(steery_sdk::params(params)?)?),
            method::MCP_LIST => result(mcp::list(&place.root, steery_sdk::params(params)?)),
            method::MODELS => {
                let _: wire::Empty = steery_sdk::params(params)?;
                result(models::list(&place.home, &place.root).await?)
            }
            method::START => result(
                drive::start(
                    &place.home,
                    &place.root,
                    &place.store,
                    steery_sdk::params(params)?,
                )
                .await?,
            ),
            method::TURN_READ => result(turn::read(steery_sdk::params(params)?)),
            method::HELD => result(drive::held(&place.store, steery_sdk::params(params)?)),
            method::IDLE => result(drive::idle(&place.store, steery_sdk::params(params)?)),
            method::STOP => result(drive::stop(&steery_sdk::params(params)?)?),
            method::RECEIPT_MARK => result(drive::mark(steery_sdk::params(params)?)?),
            method::RECEIPT_FIND => result(drive::find(steery_sdk::params(params)?)?),
            method::TERMINAL => result(drive::terminal(&place.store, steery_sdk::params(params)?)?),
            _ => Err(Error::Unknown),
        }
    }
}
