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
/// `models` last listed them, the buckets its last `capacity` counted, which name the
/// bucket a limited turn spends, and the Antigravity windows whose own door it follows.
pub struct Driver {
    place: OnceLock<Place>,
    changes: steery_sdk::listing::Changes,
    listed: Arc<Mutex<Vec<harness::Model>>>,
    refreshed: AtomicBool,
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

/// Isolated `0700` temporary `HOME` and empty working directory for non-conversational
/// `agy` probes (`agy models`, `agy acp` model listing, `agy usage --json`, `agy login --status`).
///
/// Antigravity boots its language server and spawns every stdio MCP server configured in
/// `$HOME/.gemini/config/mcp_config.json` (plus plugins and `$HOME/.agents`) even for
/// read-only subcommands like `agy usage --json` and `agy models`. Projecting `HOME` with an
/// empty `.gemini/config/` and no `.agents` keeps Google Keychain and file-token auth intact
/// under `.gemini/antigravity-cli` without ever launching user MCP servers or OAuth tabs.
pub(crate) struct ProbeHome {
    root: PathBuf,
    home: PathBuf,
    cwd: PathBuf,
}

impl ProbeHome {
    pub(crate) fn new(real_home: &Path) -> Result<Self, String> {
        use std::sync::atomic::AtomicU64;
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let root = std::env::temp_dir().join(format!(
            "steery-agy-probe-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        let home = root.join("home");
        let cwd = root.join("cwd");
        let gemini = home.join(".gemini");
        let config = gemini.join("config");

        let setup = || -> Result<(), String> {
            let _ = std::fs::remove_dir_all(&root);
            for dir in [&root, &home, &cwd, &gemini, &config] {
                steery_driver_common::fs::create_dir_0700(dir)
                    .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
            }
            match std::fs::read_dir(real_home) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry
                            .map_err(|e| format!("cannot read {}: {e}", real_home.display()))?;
                        let name = entry.file_name();
                        if name == ".gemini" || name == ".agents" {
                            continue;
                        }
                        let src = entry.path();
                        if src == root {
                            continue;
                        }
                        steery_driver_common::isolation::symlink_replace(&src, &home.join(&name))?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot read {}: {e}", real_home.display())),
            }
            let real_gemini = real_home.join(".gemini");
            match std::fs::read_dir(&real_gemini) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry
                            .map_err(|e| format!("cannot read {}: {e}", real_gemini.display()))?;
                        let name = entry.file_name();
                        if name == "config" {
                            continue;
                        }
                        steery_driver_common::isolation::symlink_replace(
                            &entry.path(),
                            &gemini.join(&name),
                        )?;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("cannot read {}: {e}", real_gemini.display())),
            }
            Ok(())
        };

        if let Err(err) = setup() {
            let _ = std::fs::remove_dir_all(&root);
            return Err(format!("cannot prepare isolated Antigravity probe home: {err}"));
        }
        Ok(Self { root, home, cwd })
    }

    pub(crate) fn home(&self) -> &Path {
        &self.home
    }

    pub(crate) fn gemini_dir(&self) -> PathBuf {
        self.home.join(".gemini")
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }
}

impl Drop for ProbeHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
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

    /// What a turn on `model`, Antigravity's id, spends: the vendor its id names, that id as
    /// the vendor's, and the one bucket of the last `capacity` that the model spends.
    fn spent(&self, model: Option<String>) -> steery_driver_common::outcome::Spent {
        let Some(vendor) = model.as_deref().and_then(vendor) else {
            return steery_driver_common::outcome::Spent::default();
        };
        let bucket = model.as_deref().and_then(|model| {
            steery_driver_common::capacity::bucket_of(
                &self.buckets.lock().unwrap_or_else(|e| e.into_inner()),
                model,
            )
        });
        steery_driver_common::outcome::Spent {
            vendor: Some(vendor.to_owned()),
            vendor_model: model,
            bucket,
        }
    }

    fn info() -> wire::HarnessInfo {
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
            hooks: hooks::table()
                .into_iter()
                .chain(crate::turn::hooks::table())
                .collect(),
            bare: true,
            bare_tools: true,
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

impl Program for Driver {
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
            store: store::Store::new(&root).with_workspaces(&params.config),
            root,
        });
        Ok(wire::Initialized {
            protocol,
            program: Harness::Antigravity.program()?,
            harness: Some(Box::new(Self::info())),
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
            method::MCP_LIST => {
                let place = self.place()?;
                result(mcp::list(
                    &place.home,
                    &place.steery_config,
                    steery_sdk::params(params)?,
                ))
            }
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
            method::QUOTA if !steery_driver_common::program::capacity(self.place()?.protocol) => {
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
                // Use cached models only for best-effort joined model-level normalization;
                // never block `start` on a live host `agy models` / `agy acp` probe or refuse
                // against host sign-in/catalog state before a bundle overlay mounts.
                let kept = self.cached_listed();
                result(drive::start(place, &kept, start)?)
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
