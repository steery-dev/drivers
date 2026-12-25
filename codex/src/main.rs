//! Steery's `codex` driver, at observe, drive and live. It reads Codex's
//! conversations from their rollouts, plans the entries that set Codex up for Steery
//! (its MCP entry, the skill, the hooks), reads Codex's hook documents and prints what
//! they answer, and reaches a live thread through Codex's own doors: the app's router for
//! a thread a window owns, a running app server's queue for one it has loaded. A turn is
//! this binary in its turn mode (`steery-driver-codex turn …`) speaking to `codex
//! app-server`.

mod appserver;
mod calls;
mod door;
mod drive;
mod events;
mod home;
mod hooks;
mod lines;
mod mcp;
mod native;
mod rollout;
mod router;
mod says;
mod setup;
mod sign_in;
mod tail;
mod trust;
mod turn;
mod words;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use serde_json::Value;
use steery_driver_common::program::{NEEDS, WAITED};
use steery_sdk::wire::{self, harness};
use steery_sdk::{Error, Notifier, Program, method, result};

/// Codex's mark, OpenAI's: one SVG path's `d` in a 24 by 24 box, filled with the even-odd rule.
const MARK: &str = "M9.205 8.658v-2.26c0-.19.072-.333.238-.428l4.543-2.616c.619-.357 1.356-.523 2.117-.523 2.854 0 4.662 2.212 4.662 4.566 0 .167 0 .357-.024.547l-4.71-2.759a.797.797 0 00-.856 0l-5.97 3.473zm10.609 8.8V12.06c0-.333-.143-.57-.429-.737l-5.97-3.473 1.95-1.118a.433.433 0 01.476 0l4.543 2.617c1.309.76 2.189 2.378 2.189 3.948 0 1.808-1.07 3.473-2.76 4.163zM7.802 12.703l-1.95-1.142c-.167-.095-.239-.238-.239-.428V5.899c0-2.545 1.95-4.472 4.591-4.472 1 0 1.927.333 2.712.928L8.23 5.067c-.285.166-.428.404-.428.737v6.898zM12 15.128l-2.795-1.57v-3.33L12 8.658l2.795 1.57v3.33L12 15.128zm1.796 7.23c-1 0-1.927-.332-2.712-.927l4.686-2.712c.285-.166.428-.404.428-.737v-6.898l1.974 1.142c.167.095.238.238.238.428v5.233c0 2.545-1.974 4.472-4.614 4.472zm-5.637-5.303l-4.544-2.617c-1.308-.761-2.188-2.378-2.188-3.948A4.482 4.482 0 014.21 6.327v5.423c0 .333.143.571.428.738l5.947 3.449-1.95 1.118a.432.432 0 01-.476 0zm-.262 3.9c-2.688 0-4.662-2.021-4.662-4.519 0-.19.024-.38.047-.57l4.686 2.71c.286.167.571.167.856 0l5.97-3.448v2.26c0 .19-.07.333-.237.428l-4.543 2.616c-.619.357-1.356.523-2.117.523zm5.899 2.83a5.947 5.947 0 005.827-4.756C22.287 18.339 24 15.84 24 13.296c0-1.665-.713-3.282-1.998-4.448.119-.5.19-.999.19-1.498 0-3.401-2.759-5.947-5.946-5.947-.642 0-1.26.095-1.88.31A5.962 5.962 0 0010.205 0a5.947 5.947 0 00-5.827 4.757C1.713 5.447 0 7.945 0 10.49c0 1.666.713 3.283 1.998 4.448-.119.5-.19 1-.19 1.499 0 3.401 2.759 5.946 5.946 5.946.642 0 1.26-.095 1.88-.309a5.96 5.96 0 004.162 1.713z";

// Many threads: most calls read files without yielding, and on one thread a slow one stops
// standard input being read; the runtime then kills the driver with every call in flight.
#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("turn") => {
            let asked = match turn::Asked::parse(args) {
                Ok(asked) => asked,
                Err(why) => {
                    eprintln!("{why}");
                    std::process::exit(2);
                }
            };
            if let Err(why) = turn::run(asked).await {
                eprintln!("{why}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Some("bundle-spec") => {
            println!("{}", bundle_spec());
            return Ok(());
        }
        Some("bundle-login") => {
            let Some(root) = std::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
            else {
                eprintln!("Codex login requires CODEX_HOME or HOME.");
                std::process::exit(1);
            };
            if let Err(why) = steery_driver_common::bundle_login::login_codex(&root).await {
                eprintln!("{why}");
                std::process::exit(1);
            }
            return Ok(());
        }
        Some("bundle-probe") => {
            let auth_path = std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
                .map(|dir| dir.join("auth.json"));
            let auth = auth_path
                .and_then(|path| std::fs::read(path).ok())
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            let probe = match auth {
                Some(auth) => steery_driver_common::bundle_probe::codex_probe(&auth).await,
                None => Default::default(),
            };
            println!("{}", probe.to_json());
            return Ok(());
        }
        Some("bundle-refresh") => {
            use steery_driver_common::bundle_probe::{
                REFRESH_EXIT_PERMANENT, REFRESH_EXIT_TRANSIENT, RefreshOutcome, refresh_codex_auth,
                write_json_0600,
            };
            let Some(auth_path) = std::env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
                .map(|dir| dir.join("auth.json"))
            else {
                eprintln!("Codex bundle has no CODEX_HOME or HOME configured.");
                std::process::exit(REFRESH_EXIT_PERMANENT as i32);
            };
            let Some(auth) = std::fs::read(&auth_path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            else {
                eprintln!("Codex bundle has no auth.json credentials to refresh. Sign in again on Mac.");
                std::process::exit(REFRESH_EXIT_PERMANENT as i32);
            };
            match refresh_codex_auth(&auth).await {
                RefreshOutcome::Refreshed(updated) => {
                    if let Err(err) = write_json_0600(&auth_path, &updated) {
                        eprintln!("writing refreshed Codex credentials: {err}");
                        std::process::exit(REFRESH_EXIT_TRANSIENT as i32);
                    }
                    return Ok(());
                }
                RefreshOutcome::Permanent(why) => {
                    eprintln!("{why}");
                    std::process::exit(REFRESH_EXIT_PERMANENT as i32);
                }
                RefreshOutcome::Transient(why) => {
                    eprintln!("{why}");
                    std::process::exit(REFRESH_EXIT_TRANSIENT as i32);
                }
            }
        }
        _ => {}
    }
    steery_sdk::serve(Codex::new).await
}

/// Declarative AI bundle mount spec emitted by `steery-driver-codex bundle-spec`.
fn bundle_spec() -> Value {
    use steery_driver_common::isolation::{exclude_globs, shield_home_paths};

    serde_json::json!({
        "provider_setup_url": "https://developers.openai.com/codex/cli/",
        "supports_bundle_login": true,
        "supports_refresh": true,
        "refresh_secrets": [
            {"path": "codex/auth.json", "json_path": "tokens.refresh_token"}
        ],
        "description": "Isolated OpenAI Codex account overlay via CODEX_HOME.",
        "recommended_tier": "member",
        "recommended_lease_mode": "exclusive",
        "workspace_state": true,
        "history_dirs": ["codex/sessions", "codex/archived_sessions"],
        "mount": {
            "env_dirs": {
                "CODEX_HOME": "codex"
            },
            "shield_home_paths": shield_home_paths(&[".codex"]),
            "exclude_globs": exclude_globs(&[
                ".tmp/",
                "archived_sessions/",
                "attachments/",
                "automations/",
                "backups/",
                "browser/",
                "cache/",
                "code-review-plugin/",
                "computer-use/",
                "dictation-history/",
                "ipc/",
                "log/",
                "logs/",
                "packages/",
                "sessions/",
                "shell_snapshots/",
                "worktrees/",
                "*.bak",
                "*.bak.*",
                "*.jsonl",
                "*.log",
                "*.sqlite",
                "*.sqlite-wal",
                "*.sqlite-shm",
                "*.db",
                "*.db-wal",
                "*.db-shm",
                "*.tmp",
                "*.tmp-*"
            ]),
            "scrub_env": [
                "OPENAI_API_KEY",
                "CODEX_API_KEY",
                "OPENAI_BASE_URL"
            ],
            "login_command": ["codex", "login"],
            "expiry_hints": [
                {"path": "codex/auth.json", "json_path": "tokens.expires_at"},
                {"path": "codex/auth.json", "json_path": "tokens.access_token"}
            ]
        }
    })
}

/// How an agent in Codex learns its conversation's id, as Steery's skill says it.
const KNOWING: &str = "Your own environment holds it: `CODEX_SESSION_ID`, which is already a UUID. It\n\
names the conversation that your person is in. When Codex started you as a sub-agent, the\n\
variable holds the same value as in the conversation that started you. Send that value, because\n\
your person looks at that conversation. `CODEX_THREAD_ID` is a different thing: the thread of\n\
this agent. Send it as `sub_agent` when you are a sub-agent. Keep `CODEX_SESSION_ID` as\n\
`external_id`.\n\
\n\
Read it from the environment when you send it. Do not read it from your own context. When Codex\n\
resumed or forked a conversation, your context holds the identifier of the conversation that it\n\
came from. Your person does not read that conversation now.";

/// How Codex's transcript file reads.
const TRANSCRIPT: &str = "One JSON record on each line. `session_meta` opens the file. `response_item` \
records hold the messages, the tool calls and their output in `payload`. `event_msg` records repeat \
them as the terminal showed them.";

/// Managed launches require permission profiles and the network proxy.
const MINIMUM: &str = "0.179.0";
const UPDATE: &str = "codex update";

/// The driver: the protocol it picked, Codex's home and conversations, from `initialize`,
/// the sign-in it started that waits for its person, the runtime's hook line from the last
/// plan this process answered (which hooks are Steery's, for the trust a person gives; none
/// after a restart, and [`trust::give`] then reads it from Codex's hooks), and the listings
/// it answered, to answer the next with only what changed.
struct Codex {
    notifier: Notifier,
    protocol: OnceLock<u32>,
    place: OnceLock<Result<drive::Drive, String>>,
    home: OnceLock<PathBuf>,
    config: OnceLock<PathBuf>,
    sign_ins: sign_in::SignIns,
    hook: std::sync::Mutex<Option<String>>,
    changes: steery_sdk::listing::Changes,
}

impl Codex {
    fn new(notifier: Notifier) -> Self {
        Self {
            notifier,
            protocol: OnceLock::new(),
            place: OnceLock::new(),
            home: OnceLock::new(),
            config: OnceLock::new(),
            sign_ins: sign_in::SignIns::default(),
            hook: std::sync::Mutex::new(None),
            changes: steery_sdk::listing::Changes::default(),
        }
    }

    /// Whether the protocol picked has needs.
    fn needs(&self) -> bool {
        self.protocol.get().is_some_and(|picked| *picked >= NEEDS)
    }

    /// Whether the protocol picked asks `capacity` in place of `models`.
    fn capacity(&self) -> bool {
        self.protocol
            .get()
            .is_some_and(|picked| steery_driver_common::program::capacity(*picked))
    }

    fn drive(&self) -> Result<&drive::Drive, Error> {
        self.place
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))?
            .as_ref()
            .map_err(|why| steery_driver_common::outcome::unclassified(why.clone()))
    }

    fn home(&self) -> Result<&PathBuf, Error> {
        self.home
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))
    }

    fn config(&self) -> Result<&PathBuf, Error> {
        self.config
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))
    }
}

impl Program for Codex {
    /// 4 to 20; 22 and 23, whose `quota` Codex answers with no
    /// group; 24 (`access`); 25 (OSC 7501 statuses); 26 (`bare.tools`); 27 (`capacity`).
    fn protocols(&self) -> &[u32] {
        &[
            4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 22, 23, 24, 25, 26, 27,
        ]
    }

    fn initialize(
        &self,
        params: &wire::InitializeParams,
        protocol: u32,
    ) -> Result<wire::Initialized, Error> {
        let protocol = *self.protocol.get_or_init(|| protocol);
        self.changes.picked(protocol);
        let _ = self.home.set(params.home.clone());
        let _ = self.config.set(params.config.clone());
        let _ = self.place.set(home::root(&params.home).map(|root| {
            let store = Arc::new(rollout::Store::new(root.clone()).with_workspaces(&params.config));
            drive::Drive {
                home: params.home.clone(),
                config: params.config.clone(),
                runtime_release: params.runtime.release.clone(),
                followers: router::Followers::new(
                    Some(root.join("ipc").join("ipc.sock")),
                    self.notifier.clone(),
                    Arc::clone(&store),
                ),
                store,
            }
        }));
        Ok(wire::Initialized {
            protocol,
            program: wire::ProgramInfo {
                id: "codex".parse().map_err(Error::invalid)?,
                kind: wire::Kind::Harness,
                release: env!("STEERY_PROGRAM_RELEASE").into(),
                label: "Codex".into(),
                short: "Cx".into(),
                tint: Some("#2f7d66".into()),
                mark: Some(MARK.into()),
            },
            harness: Some(Box::new(info(protocol))),
            machine: None,
            settings: Vec::new(),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        match method {
            method::SETUP_PLAN => {
                let setup: wire::harness::Setup = steery_sdk::params(params)?;
                *self.hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(setup.hook.clone());
                result(
                    setup::plan(
                        self.home()?,
                        self.config()?,
                        setup,
                        self.protocol.get().copied().unwrap_or_default(),
                    )
                    .await?,
                )
            }
            method::SESSIONS_LIST => {
                let asked: wire::harness::List = steery_sdk::params(params)?;
                let after = asked.after.clone();
                result(self.changes.answer(
                    after.as_deref(),
                    steery_driver_common::wire::sanitize_listed(self.drive()?.store.list(asked)),
                ))
            }
            method::SESSIONS_LOCATE => result(steery_driver_common::wire::sanitize_located(
                self.drive()?.store.locate(steery_sdk::params(params)?)?,
            )),
            method::SESSIONS_READ => {
                let mut read = self.drive()?.store.read(steery_sdk::params(params)?)?;
                // A runtime older than `waited` or `error` rejects a field it does not know.
                let picked = self.protocol.get().copied();
                if picked.is_none_or(|picked| picked < WAITED) {
                    events::without_waited(&mut read.events);
                }
                if picked.is_none_or(|picked| !steery_driver_common::program::call_error(picked)) {
                    events::without_error(&mut read.events);
                }
                result(read)
            }
            method::SESSIONS_FOLD => {
                let _: harness::Fold = steery_sdk::params(params)?;
                Err(Error::refused(
                    steery_sdk::refusal::Word::SelectionUnsupported,
                    "Codex has no plugin door that sends its records",
                ))
            }
            method::HOOK_READ => {
                let picked = self.protocol.get().copied().unwrap_or_default();
                result(hooks::read(steery_sdk::params(params)?, picked)?)
            }
            method::HOOK_ANSWER => result(hooks::answer(steery_sdk::params(params)?)?),
            method::MCP_LIST => result(
                mcp::list(
                    &drive::binary()?,
                    self.drive()?.store.root(),
                    steery_sdk::params(params)?,
                )
                .await?,
            ),
            method::HELD => result(self.drive()?.held(steery_sdk::params(params)?).await?),
            method::IDLE => result(self.drive()?.idle(steery_sdk::params(params)?).await?),
            method::MODELS if !self.capacity() => {
                let _: wire::Empty = steery_sdk::params(params)?;
                let picked = self.protocol.get().copied().unwrap_or_default();
                result(self.drive()?.models(picked).await?)
            }
            method::CAPACITY if self.capacity() => {
                let _: wire::Empty = steery_sdk::params(params)?;
                let picked = self.protocol.get().copied().unwrap_or_default();
                result(self.drive()?.capacity(picked).await?)
            }
            method::QUOTA
                if steery_driver_common::program::quota(
                    self.protocol.get().copied().unwrap_or_default(),
                ) =>
            {
                let _: wire::Empty = steery_sdk::params(params)?;
                result(harness::Quota { groups: Vec::new() })
            }
            method::START => result(self.drive()?.start(steery_sdk::params(params)?)?),
            method::TURN_READ => {
                let read: harness::TurnRead = steery_sdk::params(params)?;
                let raw = read.line.clone();
                let mut line = drive::turn_line(read);
                let picked = self.protocol.get().copied();
                if picked.is_none_or(|picked| !steery_driver_common::program::call_error(picked)) {
                    events::without_error(&mut line.events);
                }
                result(steery_driver_common::outcome::turn_line(
                    picked.unwrap_or_default(),
                    &raw,
                    line,
                    None,
                    drive::spent,
                ))
            }
            method::STOP => result(self.drive()?.stop(steery_sdk::params(params)?).await?),
            method::RECEIPT_MARK => result(self.drive()?.mark(steery_sdk::params(params)?).await?),
            method::RECEIPT_FIND => result(self.drive()?.find(steery_sdk::params(params)?).await?),
            method::READER => result(drive::reader(steery_sdk::params(params)?).await?),
            method::READER_READ => result(drive::reader_read(steery_sdk::params(params)?)?),
            method::TERMINAL => result(self.drive()?.terminal(steery_sdk::params(params)?)?),
            method::SAY => result(self.drive()?.say(steery_sdk::params(params)?).await?),
            method::PICK => result(self.drive()?.pick(steery_sdk::params(params)?).await?),
            method::NEEDS_GIVE if self.needs() => {
                let give: wire::harness::Give = steery_sdk::params(params)?;
                let root = self.drive()?.store.root();
                if give.need == trust::NEED {
                    let hook = self.hook.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    result(trust::give(&drive::binary()?, root, hook.as_deref(), give).await?)
                } else {
                    let given = self.sign_ins.give(root, give).await?;
                    // The sign-in is done: the next probe with no answer plans no need.
                    if matches!(given, wire::harness::Given::Done { .. }) {
                        setup::SIGNED.forget();
                    }
                    result(given)
                }
            }
            _ => Err(Error::Unknown),
        }
    }
}

/// Codex as Steery reads it, under the protocol picked.
fn info(protocol: u32) -> wire::HarnessInfo {
    wire::HarnessInfo {
        levels: wire::Level::ALL.to_vec(),
        minimum: Some(wire::Minimum {
            release: MINIMUM.into(),
            update: Some(UPDATE.into()),
        }),
        sign_in: Some("run `codex login` in a terminal".into()),
        knowing: KNOWING.into(),
        taste: None,
        lines: wire::Lines::Agent,
        hosted: Default::default(),
        transcript: Some(TRANSCRIPT.into()),
        identity: wire::Identity {
            executables: vec!["codex".into()],
            package: Some("@openai/codex".into()),
            session_variable: Some("CODEX_SESSION_ID".into()),
            // One MCP client serves every thread Codex runs, so the entry sends no
            // `Steery-External-Id`; since 0.158 each `tools/call` names the conversation in
            // `_meta.sessionId` (a sub-agent's lead, as `CODEX_SESSION_ID` does) and the
            // calling thread in `_meta.threadId`. A call made in code mode's `exec` runs no
            // hook (openai/codex#23411), so this is the only word of whose it is.
            call_meta: (protocol >= steery_sdk::CALL_META).then(|| wire::CallMeta {
                session: "sessionId".into(),
                sub_agent: Some("threadId".into()),
            }),
        },
        setup: wire::SetupFacts {
            skill: wire::SkillAt::Listed,
            cuts_tool_text: false,
            call_bound: None,
        },
        // Every tool, MCP server, rule file, extension and history write is closed for one
        // run; told no model, it runs the person's own.
        reader: Some(wire::ReaderFacts {
            sealed: wire::Sealed {
                tools: true,
                mcp: true,
                instructions: true,
                extensions: true,
                history: true,
            },
            known: Vec::new(),
            unnamed: true,
        }),
        facts: wire::HarnessFacts {
            // The driver sends no `sessions/touched`: the runtime sweeps its threads.
            touches: false,
            by_file: false,
            // `thread/resume` takes no folder: the thread runs where it ran.
            resumes_in_place: false,
            forks_beside: true,
            // Re-assert model and reasoning effort on every continue so resumed turns in
            // isolated homes or across account switches never revert to Codex's default.
            keeps: wire::Keeps {
                model: false,
                thinking: false,
            },
            door: Some(harness::LiveDoor::Picks),
            checks_idle: false,
            worktrees: true,
            acts: vec![
                harness::Act::Continue,
                harness::Act::Fork,
                harness::Act::New,
            ],
        },
        hooks: hooks::declared(protocol),
        bare: steery_driver_common::program::bare(protocol),
        bare_tools: steery_driver_common::program::bare_tools(protocol),
        // `thread/start` names its own thread: `start`'s `session_key` goes to no harness.
        preset: false,
        methods: steery_driver_common::capacity::methods(&[
            method::OUTCOME,
            method::SETUP_PLAN,
            method::NEEDS_GIVE,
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
            method::READER,
            method::READER_READ,
            method::TERMINAL,
            method::SAY,
            method::PICK,
        ]),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundle_spec_shields_agents_and_excludes_ambient_customizations() {
        let spec = super::bundle_spec();
        let shields: Vec<&str> = spec["mount"]["shield_home_paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(shields.contains(&".codex"));
        assert!(shields.contains(&".agents"));
        let excludes: Vec<&str> = spec["mount"]["exclude_globs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for glob in ["skills/", "prompts/", "AGENTS.md", "mcp.json", ".mcp.json"] {
            assert!(excludes.contains(&glob), "missing exclude {glob}");
        }
        assert_eq!(
            spec["refresh_secrets"],
            serde_json::json!([
                {"path": "codex/auth.json", "json_path": "tokens.refresh_token"}
            ])
        );
    }

    #[test]
    fn info_requires_runtime_to_reassert_model_and_thinking_on_continue() {
        let info = super::info(*steery_sdk::PROTOCOLS.last().unwrap());
        assert!(!info.facts.keeps.model);
        assert!(!info.facts.keeps.thinking);
    }
}
