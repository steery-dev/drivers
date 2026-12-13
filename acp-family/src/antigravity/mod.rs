//! Steery's driver for Google's Antigravity CLI at live: it reads Antigravity's
//! conversations from `<root>/brain/<id>/`, plans the entries that set Antigravity up for
//! Steery, reads its hooks' moments, lists the MCP servers it loads and the models it
//! offers, starts Antigravity's turns through its own ACP server, and reaches a conversation
//! open in an Antigravity window through that window's own server.
mod door;
pub(crate) mod drive;
mod events;
mod hooks;
mod live;
mod mcp;
mod models;
mod quota;
mod setup;
mod steps;
mod store;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::Harness;
use serde_json::Value;
use steery_sdk::wire::{self, harness};
use steery_sdk::{Error, Program, method, refusal, result};

/// How an agent works best in Antigravity: Steery's skill says it after Steery's own taste
/// (protocol 21). Claude Opus has more taste for design than the other models Antigravity runs.
const TASTE: &str = "- Give design, UI and visual work to a Claude Opus subagent in this same \
Antigravity session. Never throw a separate session for design work. Claude Opus models have \
more taste for design.";

/// The oldest release whose transcripts, hooks and settings this driver reads.
pub(crate) const MINIMUM: &str = "1.5.5";

/// The variable Antigravity sets to the conversation's id for its hooks and for every
/// command its shell tool runs.
pub(crate) const SESSION_VARIABLE: &str = "ANTIGRAVITY_CONVERSATION_ID";

/// The driver: what `initialize` said, the listings it answered, Antigravity's models as
/// `models` last listed them, which `start` checks a pick against, whether that listing
/// found Antigravity signed out, and the Antigravity windows whose own door it follows.
pub struct Driver {
    place: OnceLock<Place>,
    changes: steery_sdk::listing::Changes,
    listed: Arc<Mutex<Vec<harness::Model>>>,
    refreshed: AtomicBool,
    signed_out: AtomicBool,
    live: Arc<live::Live>,
}

/// The protocol picked, the person's home, Steery's config folder, Antigravity's root, and
/// what was read of its conversations.
pub(crate) struct Place {
    pub protocol: u32,
    pub home: PathBuf,
    pub steery_config: PathBuf,
    pub root: PathBuf,
    store: store::Store,
}

/// Antigravity CLI's root: no variable moves it, and its app and IDE keep theirs beside it
/// (`antigravity`, `antigravity-ide`).
pub(crate) fn root(home: &Path) -> PathBuf {
    home.join(".gemini/antigravity-cli")
}

/// The folder Antigravity shares with its app and IDE: hooks, MCP servers, skills.
pub(crate) fn config(home: &Path) -> PathBuf {
    home.join(".gemini/config")
}

/// The `agy` that Steery runs: the first on `PATH`, else where its installer puts it, which
/// a runtime started outside a login shell may not have on its `PATH`.
pub(crate) fn binary(home: &Path) -> Option<PathBuf> {
    steery_driver_common::program::on_path("agy")
        .or_else(|| steery_driver_common::program::executable(home.join(".local/bin/agy")))
}

impl Driver {
    pub fn new(notifier: steery_sdk::Notifier) -> Self {
        let listed = Arc::default();
        Self {
            place: OnceLock::new(),
            changes: steery_sdk::listing::Changes::default(),
            live: Arc::new(live::Live::new(notifier, Arc::clone(&listed))),
            listed,
            refreshed: AtomicBool::new(false),
            signed_out: AtomicBool::new(false),
        }
    }

    fn place(&self) -> Result<&Place, Error> {
        self.place
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))
    }

    fn store(&self) -> Result<&store::Store, Error> {
        Ok(&self.place()?.store)
    }

    /// Models already in memory (preloaded from `antigravity/models.json` at `initialize`
    /// and updated by `models`), without spawning `agy models` or `agy acp`.
    fn cached_listed(&self) -> Vec<harness::Model> {
        self.listed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Antigravity's models as `models` last listed them, listed now where this driver has
    /// not refreshed them since it started: the runtime asks again only every few minutes,
    /// and a model Antigravity names with its level written on (`gemini-4-neon-high`) is read
    /// as a listed model and level by this list alone ([`models::run_of`]). A list that fails
    /// keeps whatever was cached on disk, else leaves none.
    async fn listed(&self) -> Vec<harness::Model> {
        let kept = self.cached_listed();
        if self.refreshed.load(Ordering::Relaxed) && !kept.is_empty() {
            return kept;
        }
        self.list()
            .await
            .map(|models| models.models)
            .unwrap_or(kept)
    }

    /// `models` now, kept for `start`, hooks (via disk cache) and the windows' state.
    async fn list(&self) -> Result<harness::Models, Error> {
        let place = self.place()?;
        let models = models::list(&place.home, &place.root).await?;
        *self.listed.lock().unwrap_or_else(|e| e.into_inner()) = models.models.clone();
        self.refreshed.store(true, Ordering::Relaxed);
        models::save_cached(&place.steery_config, &models.models);
        self.signed_out
            .store(models.signed_in == Some(false), Ordering::Relaxed);
        Ok(models)
    }

    fn info(protocol: u32) -> wire::HarnessInfo {
        wire::HarnessInfo {
            levels: vec![wire::Level::Observe, wire::Level::Drive, wire::Level::Live],
            minimum: Some(wire::Minimum {
                release: MINIMUM.into(),
                update: Some("agy update".into()),
            }),
            sign_in: Some(
                "run `agy` in a terminal and sign in with Google, or set `GEMINI_API_KEY`".into(),
            ),
            knowing: format!(
                "Antigravity sets `{SESSION_VARIABLE}` to the conversation's id in the\n\
                 environment of every command it runs. Describe with `harness` `antigravity`\n\
                 and `external_id` that value. Where it is unset, describe nothing."
            ),
            taste: Some(TASTE.into()),
            lines: wire::Lines::Agent,
            hosted: Default::default(),
            transcript: Some(
                "One JSON step on each line of `brain/<id>/.system_generated/logs/\
                 transcript_full.jsonl`, appended in place: `step_index`, `source`, `type` \
                 (`USER_INPUT`, `PLANNER_RESPONSE`, `GENERIC`, `SYSTEM_MESSAGE`, \
                 `ERROR_MESSAGE`), `status`, `created_at`, and its `content`, `thinking`, \
                 `tool_calls`, token counts or `error`."
                    .into(),
            ),
            identity: wire::Identity {
                executables: vec!["agy".into()],
                package: None,
                session_variable: Some(SESSION_VARIABLE.into()),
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
                forks_beside: false,
                keeps: wire::Keeps {
                    model: false,
                    thinking: false,
                },
                door: Some(harness::LiveDoor::Keeps),
                checks_idle: false,
                worktrees: false,
                acts: vec![harness::Act::Continue, harness::Act::New],
                touches: false,
            },
            // Antigravity's own hooks, and the moments of a turn this driver runs.
            hooks: hooks::table(protocol)
                .into_iter()
                .chain(crate::turn::hooks::table(protocol))
                .collect(),
            bare: false,
        }
    }
}

impl Program for Driver {
    fn initialize(&self, params: &wire::InitializeParams) -> Result<wire::Initialized, Error> {
        let protocol = steery_driver_common::program::protocol_quota(&params.protocol, |offered| {
            steery_driver_common::program::protocol_taste(offered, |offered| {
                steery_driver_common::program::protocol_track_external(
                    offered,
                    steery_driver_common::program::protocol,
                )
            })
        })
        .ok_or_else(|| Error::invalid(steery_driver_common::program::unspoken()))?;
        let root = root(&params.home);
        let cached = models::load_cached(&params.config);
        if !cached.is_empty() {
            *self.listed.lock().unwrap_or_else(|e| e.into_inner()) = cached;
        }
        let _ = self.place.set(Place {
            protocol,
            home: params.home.clone(),
            steery_config: params.config.clone(),
            store: store::Store::new(&root),
            root,
        });
        self.changes.picked(protocol);
        Ok(wire::Initialized {
            protocol,
            program: Harness::Antigravity.program()?,
            harness: Some(Box::new(Self::info(protocol))),
            machine: None,
            settings: Vec::new(),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        match method {
            method::SESSIONS_LIST => {
                let asked: harness::List = steery_sdk::params(params)?;
                let after = asked.after.clone();
                result(self.changes.answer(
                    after.as_deref(),
                    steery_driver_common::wire::sanitize_listed(self.store()?.list(asked)),
                ))
            }
            method::SESSIONS_LOCATE => result(steery_driver_common::wire::sanitize_located(
                self.store()?.locate(steery_sdk::params(params)?)?,
            )),
            method::SESSIONS_READ => result(self.store()?.read(steery_sdk::params(params)?)?),
            method::SESSIONS_FOLD => {
                let _: harness::Fold = steery_sdk::params(params)?;
                Err(Error::refused(
                    refusal::SELECTION_UNSUPPORTED,
                    "Antigravity CLI has no plugin door that sends its records",
                ))
            }
            method::SETUP_PLAN => {
                let place = self.place()?;
                result(
                    setup::plan(
                        &place.home,
                        &place.root,
                        &place.steery_config,
                        steery_sdk::params(params)?,
                        place.protocol,
                    )
                    .await,
                )
            }
            method::MCP_LIST => result(mcp::list(&self.place()?.home, steery_sdk::params(params)?)),
            method::HOOK_READ => {
                let read: harness::HookRead = steery_sdk::params(params)?;
                if [crate::turn::hooks::PERMISSION, crate::turn::hooks::ENDED]
                    .contains(&read.event.as_str())
                {
                    result(hooks::turn(self.store()?, read)?)
                } else {
                    let listed = self.cached_listed();
                    result(hooks::read(self.store()?, &listed, read)?)
                }
            }
            method::HOOK_ANSWER => {
                let answer: harness::HookAnswer = steery_sdk::params(params)?;
                if [crate::turn::hooks::PERMISSION, crate::turn::hooks::ENDED]
                    .contains(&answer.event.as_str())
                {
                    result(crate::turn::hooks::answer(drive::LABEL, answer)?)
                } else {
                    result(hooks::answer(answer)?)
                }
            }
            method::MODELS => {
                let _: wire::Empty = steery_sdk::params(params)?;
                result(self.list().await?)
            }
            method::QUOTA if steery_driver_common::program::quota(self.place()?.protocol) => {
                let _: wire::Empty = steery_sdk::params(params)?;
                let listed = self.listed().await;
                result(quota::read(&self.place()?.home, &listed).await?)
            }
            method::HELD => {
                let held: harness::Held = steery_sdk::params(params)?;
                match self.live.held(self.store()?, &held.external_id).await {
                    Some(holder) => result(harness::HeldBy::Holder(holder)),
                    None => result(drive::held(self.place()?, &held)?),
                }
            }
            method::SAY => result(
                self.live
                    .say(self.store()?, steery_sdk::params(params)?)
                    .await?,
            ),
            method::PICK => {
                let _: harness::Pick = steery_sdk::params(params)?;
                Err(Error::refused(
                    refusal::SELECTION_UNSUPPORTED,
                    "an Antigravity window runs the model its person picked in it; its server \
                     takes a model only together with words",
                ))
            }
            method::IDLE => result(drive::idle(self.place()?, &steery_sdk::params(params)?)),
            method::START => {
                let start: harness::Start = steery_sdk::params(params)?;
                let place = self.place()?;
                let kept = self.cached_listed();
                // Use the disk-preloaded model list immediately on cold start so `start`
                // never blocks ~8s on `agy models` + `agy acp` when the cache already knows
                // the pick. Fall back to a live refresh only when the cache is empty or does
                // not recognize the requested model or thinking level.
                if !kept.is_empty() {
                    match drive::start(
                        place,
                        &kept,
                        self.signed_out.load(Ordering::Relaxed),
                        start.clone(),
                    ) {
                        Ok(launch) => return result(launch),
                        Err(Error::Refused { ref word, .. })
                            if !self.refreshed.load(Ordering::Relaxed)
                                && matches!(
                                    word.as_str(),
                                    refusal::MODEL_MISSING | refusal::SELECTION_UNSUPPORTED
                                ) => {}
                        Err(err) => return Err(err),
                    }
                }
                let listed = self.listed().await;
                result(drive::start(
                    place,
                    &listed,
                    self.signed_out.load(Ordering::Relaxed),
                    start,
                )?)
            }
            method::TURN_READ => result(crate::turn::drive::turn_line(
                drive::LABEL,
                steery_sdk::params(params)?,
            )),
            method::STOP => {
                let stop: harness::Stop = steery_sdk::params(params)?;
                match stop.holder {
                    harness::Holder::Person {
                        stop: harness::HolderStop::Owner(_),
                        ..
                    } => result(self.live.stop(self.store()?, &stop).await?),
                    _ => result(crate::turn::drive::stop(drive::LABEL, &stop)?),
                }
            }
            method::RECEIPT_MARK => {
                result(drive::mark(self.place()?, &steery_sdk::params(params)?)?)
            }
            method::RECEIPT_FIND => {
                result(drive::find(self.place()?, &steery_sdk::params(params)?)?)
            }
            method::TERMINAL => result(drive::terminal(
                self.place()?,
                &steery_sdk::params(params)?,
            )?),
            _ => Err(Error::Unknown),
        }
    }
}
