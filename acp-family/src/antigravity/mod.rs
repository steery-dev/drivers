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
pub(crate) mod quota;
mod setup;
mod steps;
mod store;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::Harness;
use serde_json::Value;
use steery_sdk::wire::{self, harness};
use steery_sdk::{Error, Program, method, result};

/// The oldest release whose transcripts, hooks and settings this driver reads.
pub(crate) const MINIMUM: &str = "1.5.5";

/// The variable Antigravity sets to the conversation's id for its hooks and for every
/// command its shell tool runs.
pub(crate) const SESSION_VARIABLE: &str = "ANTIGRAVITY_CONVERSATION_ID";

/// The driver: what `initialize` said, the listings it answered, Antigravity's models as
/// `models` last listed them, which `start` checks a pick against, whether that listing
/// found Antigravity signed out, the buckets its last `capacity` counted, which name the
/// bucket a limited turn spends, and the Antigravity windows whose own door it follows.
pub struct Driver {
    place: OnceLock<Place>,
    changes: steery_sdk::listing::Changes,
    listed: Arc<Mutex<Vec<harness::Model>>>,
    refreshed: AtomicBool,
    signed_out: AtomicBool,
    buckets: Mutex<Vec<steery_sdk::wire::capacity::Bucket>>,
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

/// The `agy` that Steery runs: the newest copy on `PATH` or where its installer puts it,
/// which a runtime started outside a login shell may not have on its `PATH`.
pub(crate) fn binary(home: &Path) -> Option<PathBuf> {
    steery_driver_common::program::newest("agy", Some(&home.join(".local/bin")))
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
            buckets: Mutex::default(),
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

    /// `capacity` (protocol 26): the models of [`Self::list`], each with the vendor its id
    /// names ([`vendor`]) and that id as the vendor's; and one Google identity, whose account
    /// `agy` never names, with the buckets `agy usage` counted ([`quota::buckets`]), kept for
    /// [`Self::spent`]. Signed out where `agy usage` or `agy models` says so. Each model says
    /// whether Antigravity reaches its endpoint ([`models::endpoint`]), probed while it lists.
    async fn capacity(&self) -> Result<steery_sdk::wire::capacity::Capacity, Error> {
        use steery_sdk::wire::capacity::{Capacity, Identity, SignedIn};
        let endpoint = models::endpoint(&self.place()?.root);
        let (models, reach) = tokio::try_join!(self.list(), async {
            Ok::<_, Error>(steery_driver_common::reach::at(endpoint, &[]).await)
        })?;
        let buckets = quota::buckets(&self.place()?.home, &models.models).await?;
        let signed_in = match &buckets {
            None => SignedIn::No,
            Some(_) => steery_driver_common::capacity::signed_in(models.signed_in),
        };
        let buckets = buckets.unwrap_or_default();
        buckets.clone_into(&mut self.buckets.lock().unwrap_or_else(|e| e.into_inner()));
        Ok(Capacity {
            identities: vec![Identity {
                vendor: "google".into(),
                account: None,
                signed_in,
                signed_in_at: None,
                buckets,
            }],
            watch: models.watch,
            models: models
                .models
                .into_iter()
                .map(|model| {
                    let vendor = vendor(&model.model).map(str::to_owned);
                    let id = vendor.as_ref().map(|_| model.model.clone());
                    steery_driver_common::capacity::model(model, vendor, id, reach.clone())
                })
                .collect(),
        })
    }

    /// What a turn on `model`, Antigravity's id, spends: the bucket of the last `capacity`
    /// that the model spends, and that bucket's owning vendor (falling back to the model's
    /// vendor when unprobed) so Antigravity's shared Google buckets never pollute unrelated
    /// vendor allowances on the same machine.
    fn spent(&self, model: Option<String>) -> steery_driver_common::outcome::Spent {
        let buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        spent_for(&buckets, model)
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
            taste: None,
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
                acts: vec![harness::Act::Continue, harness::Act::Fork, harness::Act::New],
                touches: false,
            },
            // Antigravity's own hooks, and the moments of a turn this driver runs.
            hooks: hooks::table(protocol)
                .into_iter()
                .chain(crate::turn::hooks::table(protocol))
                .collect(),
            bare: steery_driver_common::program::bare(protocol),
            bare_tools: steery_driver_common::program::bare_tools(protocol),
            // `agy acp` names its own session: `start`'s `session_key` goes to no harness.
            preset: false,
            methods: steery_driver_common::capacity::methods(&[
                method::OUTCOME,
                method::SETUP_PLAN,
                method::SESSIONS_LIST,
                method::SESSIONS_LOCATE,
                method::SESSIONS_READ,
                method::SESSIONS_FOLD,
                method::MCP_LIST,
                method::HOOK_READ,
                method::HOOK_ANSWER,
                method::HELD,
                method::IDLE,
                method::CAPACITY,
                method::START,
                method::TURN_READ,
                method::STOP,
                method::RECEIPT_MARK,
                method::RECEIPT_FIND,
                method::TERMINAL,
                method::SAY,
                method::PICK,
            ]),
        }
    }
}

/// The vendor that Antigravity's model id `model` names: `gemini-*` Google's, `claude-*`
/// Anthropic's, `gpt-*` OpenAI's.
fn vendor(model: &str) -> Option<&'static str> {
    [("gemini-", "google"), ("claude-", "anthropic"), ("gpt-", "openai")]
        .into_iter()
        .find(|(prefix, _)| model.starts_with(prefix))
        .map(|(_, vendor)| vendor)
}

fn spent_for(
    buckets: &[steery_sdk::wire::capacity::Bucket],
    model: Option<String>,
) -> steery_driver_common::outcome::Spent {
    let bucket = model
        .as_deref()
        .and_then(|model| steery_driver_common::capacity::bucket_of(buckets, model));
    let owning_vendor = bucket
        .as_deref()
        .and_then(|bucket| bucket.split_once(':').map(|(v, _)| v))
        .or_else(|| model.as_deref().and_then(vendor));
    let Some(owning_vendor) = owning_vendor else {
        return steery_driver_common::outcome::Spent::default();
    };
    steery_driver_common::outcome::Spent {
        vendor: Some(owning_vendor.to_owned()),
        vendor_model: model,
        bucket,
    }
}

impl Program for Driver {
    /// 4 to 14; 20, 21 (taste), 22 (`quota`); 23 and 24, whose models
    /// run themselves and say their road; 25 (OSC 7501 statuses); 26 (`bare.tools`); 27 (`capacity`).
    fn protocols(&self) -> &[u32] {
        &[4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 20, 21, 22, 23, 24, 25, 26, 27]
    }

    fn initialize(
        &self,
        params: &wire::InitializeParams,
        protocol: u32,
    ) -> Result<wire::Initialized, Error> {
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
                Err(Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, "Antigravity CLI has no plugin door that sends its records"))
            }
            method::SETUP_PLAN => {
                let place = self.place()?;
                result(
                    setup::plan(
                        &place.home,
                        &place.root,
                        &place.steery_config,
                        steery_sdk::params(params)?,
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
            method::MODELS if !steery_driver_common::program::capacity(self.place()?.protocol) => {
                let _: wire::Empty = steery_sdk::params(params)?;
                result(self.list().await?)
            }
            method::QUOTA
                if steery_driver_common::program::quota(self.place()?.protocol)
                    && !steery_driver_common::program::capacity(self.place()?.protocol) =>
            {
                let _: wire::Empty = steery_sdk::params(params)?;
                let listed = self.listed().await;
                result(quota::read(&self.place()?.home, &listed).await?)
            }
            method::CAPACITY if steery_driver_common::program::capacity(self.place()?.protocol) => {
                let _: wire::Empty = steery_sdk::params(params)?;
                result(self.capacity().await?)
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
                Err(Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, "an Antigravity window runs the model its person picked in it; its server \
                 takes a model only together with words"))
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
                        Err(Error::Refused(ref outcome))
                            if !self.refreshed.load(Ordering::Relaxed)
                                && matches!(
                                    outcome.word,
                                    steery_sdk::refusal::Word::ModelMissing
                                        | steery_sdk::refusal::Word::SelectionUnsupported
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
            method::TURN_READ => {
                let read: harness::TurnRead = steery_sdk::params(params)?;
                let line = read.line.clone();
                let turn = read.turn.clone();
                let said = crate::turn::drive::turn_line(drive::LABEL, read);
                result(steery_driver_common::outcome::turn_line(
                    self.place()?.protocol,
                    &line,
                    said,
                    None,
                    |_| self.spent(crate::turn::drive::model(&turn)),
                ))
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spent_uses_bucket_owning_vendor_before_model_prefix() {
        let models = steery_driver_common::capacity::spent_by(vec![
            "claude-opus-4-6-thinking".into(),
        ])
        .unwrap();
        let buckets = vec![steery_driver_common::capacity::bucket(
            "google:3p".into(),
            models,
            Vec::new(),
        )];
        let spent = spent_for(&buckets, Some("claude-opus-4-6-thinking".into()));
        assert_eq!(spent.vendor.as_deref(), Some("google"));
        assert_eq!(spent.bucket.as_deref(), Some("google:3p"));
        assert_eq!(
            spent.vendor_model.as_deref(),
            Some("claude-opus-4-6-thinking")
        );

        let fallback = spent_for(&buckets, Some("claude-sonnet-4-6".into()));
        assert_eq!(fallback.vendor.as_deref(), Some("anthropic"));
        assert_eq!(fallback.bucket, None);
    }
}
