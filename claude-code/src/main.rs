//! Steery's `claude-code` driver, at observe, drive and live. It reads Claude
//! Code's conversations from their transcripts, plans the entries that set Claude Code up
//! for Steery, answers its hooks, plans and follows its background sessions' turns,
//! reaches a live session through the inbox socket Claude Code opens for it, and says how
//! each live session stands ([`state`]), naming the turn that took each of Steery's says
//! ([`says`]).
//!
//! Run as `steery-driver-claude-code turn …`, it is one turn's follower ([`turn`]), which
//! `start` plans.

mod agents;
mod calls;
mod context;
mod door;
mod drive;
mod events;
mod hooks;
mod live;
mod mcp;
mod quota;
mod registry;
mod says;
mod setup;
mod sign_in;
mod state;
mod transcripts;
mod tree;
mod turn;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde_json::Value;
use steery_driver_common::program::newest;
use steery_sdk::wire::{self, harness};
use steery_sdk::{Error, Notifier, Program, method, result};

/// Claude Code's mark: one SVG path's `d` in a 24 by 24 box, filled with the even-odd rule.
const MARK: &str = "M4.709 15.955l4.72-2.647.08-.23-.08-.128H9.2l-.79-.048-2.698-.073-2.339-.097-2.266-.122-.571-.121L0 11.784l.055-.352.48-.321.686.06 1.52.103 2.278.158 1.652.097 2.449.255h.389l.055-.157-.134-.098-.103-.097-2.358-1.596-2.552-1.688-1.336-.972-.724-.491-.364-.462-.158-1.008.656-.722.881.06.225.061.893.686 1.908 1.476 2.491 1.833.365.304.145-.103.019-.073-.164-.274-1.355-2.446-1.446-2.49-.644-1.032-.17-.619a2.97 2.97 0 01-.104-.729L6.283.134 6.696 0l.996.134.42.364.62 1.414 1.002 2.229 1.555 3.03.456.898.243.832.091.255h.158V9.01l.128-1.706.237-2.095.23-2.695.08-.76.376-.91.747-.492.584.28.48.685-.067.444-.286 1.851-.559 2.903-.364 1.942h.212l.243-.242.985-1.306 1.652-2.064.73-.82.85-.904.547-.431h1.033l.76 1.129-.34 1.166-1.064 1.347-.881 1.142-1.264 1.7-.79 1.36.073.11.188-.02 2.856-.606 1.543-.28 1.841-.315.833.388.091.395-.328.807-1.969.486-2.309.462-3.439.813-.042.03.049.061 1.549.146.662.036h1.622l3.02.225.79.522.474.638-.079.485-1.215.62-1.64-.389-3.829-.91-1.312-.329h-.182v.11l1.093 1.068 2.006 1.81 2.509 2.33.127.578-.322.455-.34-.049-2.205-1.657-.851-.747-1.926-1.62h-.128v.17l.444.649 2.345 3.521.122 1.08-.17.353-.608.213-.668-.122-1.374-1.925-1.415-2.167-1.143-1.943-.14.08-.674 7.254-.316.37-.729.28-.607-.461-.322-.747.322-1.476.389-1.924.315-1.53.286-1.9.17-.632-.012-.042-.14.018-1.434 1.967-2.18 2.945-1.726 1.845-.414.164-.717-.37.067-.662.401-.589 2.388-3.036 1.44-1.882.93-1.086-.006-.158h-.055L4.132 18.56l-1.13.146-.487-.456.061-.746.231-.243 1.908-1.312-.006.006z";

fn main() -> std::process::ExitCode {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some(turn::MODE) => return turn::run(args),
        Some(turn::HEARD) => return turn::heard(args),
        Some("bundle-spec") => {
            println!("{}", bundle_spec());
            return std::process::ExitCode::SUCCESS;
        }
        Some("bundle-login") => {
            let root = std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")));
            let Some(root) = root else {
                eprintln!("Claude Code login requires CLAUDE_CONFIG_DIR or HOME.");
                return std::process::ExitCode::FAILURE;
            };
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| format!("starting login runtime: {err}"))
                .and_then(|rt| rt.block_on(steery_driver_common::bundle_login::login_claude(&root)));
            return match result {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(why) => {
                    eprintln!("{why}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
        Some("bundle-probe") => {
            let probe = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .map(|rt| rt.block_on(drive::bundle_probe()))
                .unwrap_or_default();
            println!("{}", probe.to_json());
            return std::process::ExitCode::SUCCESS;
        }
        Some("bundle-refresh") => {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    (
                        steery_driver_common::bundle_probe::REFRESH_EXIT_TRANSIENT,
                        format!("starting refresh runtime: {err}"),
                    )
                })
                .and_then(|rt| rt.block_on(drive::bundle_refresh()));
            return match result {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err((code, why)) => {
                    eprintln!("{why}");
                    std::process::ExitCode::from(code)
                }
            };
        }
        _ => {}
    }
    // Many threads: most calls read files without yielding, and on one thread a slow one
    // stops standard input being read; the runtime then kills the driver with every call in
    // flight.
    let served = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .and_then(|runtime| runtime.block_on(steery_sdk::serve(ClaudeCode::new)));
    match served {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Declarative AI bundle mount spec emitted by `steery-driver-claude-code bundle-spec`.
fn bundle_spec() -> Value {
    use steery_driver_common::isolation::{
        ANTHROPIC_SCRUB_ENV, exclude_globs, scrub_env, shield_home_paths,
    };

    serde_json::json!({
        "provider_setup_url": "https://code.claude.com/docs/en/setup",
        "supports_bundle_login": true,
        "supports_refresh": true,
        "description": "Private Claude Code account in CLAUDE_CONFIG_DIR.",
        "recommended_tier": "member",
        "recommended_lease_mode": "exclusive",
        "workspace_state": true,
        "history_dirs": ["claude/projects", "claude/sessions"],
        "mount": {
            "env_dirs": {
                "CLAUDE_CONFIG_DIR": "claude"
            },
            "host_dirs": {
                "claude": ".claude"
            },
            "shield_home_paths": shield_home_paths(&[".claude", ".claude.json"]),
            "static_env": {"STEERY_CLAUDE_BUNDLE": "1"},
            "session_state_globs": [
                "projects/",
                "sessions/",
                "jobs/",
                "session-env/",
                "file-history/",
                "todos/",
                "history.jsonl"
            ],
            "exclude_globs": exclude_globs(&[
                "agents/",
                "backups/",
                "bridge-spawn/",
                "cache/",
                "chrome/",
                "commands/",
                "daemon/",
                "debug/",
                "downloads/",
                "file-history/",
                "hooks/",
                "ide/",
                "jobs/",
                "paste-cache/",
                "plugins/",
                "projects/",
                "scheduled-tasks/",
                "session-env/",
                "sessions/",
                "settings.json",
                "settings.local.json",
                "shell-snapshots/",
                "statsig/",
                "tasks/",
                "telemetry/",
                "todos/",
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
                "*.tmp"
            ]),
            "scrub_env": scrub_env(
                ANTHROPIC_SCRUB_ENV,
                &["CLAUDE_SECURESTORAGE_CONFIG_DIR", crate::sign_in::KEY_MARKER],
            ),
            "login_command": ["claude", "auth", "login"],
            "expiry_hints": [
                {"path": "claude/.credentials.json", "json_path": "claudeAiOauth.expiresAt"}
            ]
        }
    })
}

/// Steery's MCP server's name in Claude Code's configuration.
pub(crate) const STEERY: &str = "steery";

/// How an agent in Claude Code learns its conversation's id, as Steery's skill says it.
/// Claude Code substitutes `${CLAUDE_SESSION_ID}` into a skill as it loads it: a skill
/// carrying that name was read back holding a UUID, and a transcript named for that same
/// UUID was written under the project. No variable in the agent's environment carries it;
/// the only other place it appears is the hook document, which a hook reads and an agent
/// cannot.
const KNOWING: &str = "Claude Code puts the identifier into this text when it loads the text, so the\n\
                       identifier is already here: `${CLAUDE_SESSION_ID}`. If you read a UUID there, send it.\n\
                       If you still read that name in braces, nothing replaced it. Then nothing else on this\n\
                       machine gives the identifier, and no variable in your environment holds it. In that\n\
                       case, describe nothing.";

/// How Claude Code's transcript file reads.
const TRANSCRIPT: &str = "One JSON record on each line. `user` and `assistant` records hold `message.content`. \
                          Each record names the record before it in `parentUuid`. The chain of the last record \
                          is the conversation.";

/// The driver: where Claude Code is, from `initialize`, the last listing of its background
/// sessions, the sign-ins it started that wait for their code, the says it gave live
/// sessions, where it says how live sessions stand ([`state`]), the listings of its
/// conversations it answered, to answer the next with only what changed, and the newest
/// refusal for quota that it read in a conversation ([`quota`]).
struct ClaudeCode {
    place: OnceLock<Place>,
    listing: drive::Listing,
    sign_ins: sign_in::SignIns,
    says: Arc<says::Says>,
    notifier: Notifier,
    changes: steery_sdk::listing::Changes,
    refusals: steery_driver_common::quota::Refusals,
}

/// The protocol the driver picked, the person's home, the runtime's config folder, and
/// Claude Code's configuration root with its conversations, or why there is none.
struct Place {
    protocol: u32,
    home: PathBuf,
    config: PathBuf,
    store: Result<Arc<transcripts::Store>, String>,
}

impl ClaudeCode {
    fn new(notifier: Notifier) -> Self {
        Self {
            place: OnceLock::new(),
            listing: drive::Listing::default(),
            sign_ins: sign_in::SignIns::default(),
            says: Arc::default(),
            notifier,
            changes: steery_sdk::listing::Changes::default(),
            refusals: steery_driver_common::quota::Refusals::default(),
        }
    }

    /// Whether the protocol picked asks `capacity` in place of `models` and `quota`.
    fn capacity(&self) -> Result<bool, Error> {
        Ok(steery_driver_common::program::capacity(
            self.place()?.protocol,
        ))
    }

    fn place(&self) -> Result<&Place, Error> {
        self.place
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))
    }

    fn store(&self) -> Result<&transcripts::Store, Error> {
        self.shared().map(|store| &**store)
    }

    /// The store, to hand to work off the async threads.
    fn shared(&self) -> Result<&Arc<transcripts::Store>, Error> {
        self.place()?
            .store
            .as_ref()
            .map_err(|why| steery_driver_common::outcome::unclassified(why.clone()))
    }

    fn root(&self) -> Result<&Path, Error> {
        Ok(self.store()?.root())
    }
}

/// Run blocking work off the async threads.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| steery_driver_common::outcome::unclassified(e.to_string()))?
}

impl Program for ClaudeCode {
    fn initialize(
        &self,
        params: &wire::InitializeParams,
        protocol: u32,
    ) -> Result<wire::Initialized, Error> {
        let store = steery_driver_common::claude::root(&params.home)
            .map(|root| Arc::new(transcripts::Store::new(root).with_workspaces(&params.config)));
        let place = Place {
            protocol,
            home: params.home.clone(),
            config: params.config.clone(),
            store,
        };
        // The first `initialize` places the driver and starts the one watcher, which runs
        // until the process ends; the SDK says nothing to a program as it shuts down.
        if self.place.set(place).is_ok()
            && let Ok(store) = &self.place()?.store
        {
            state::watch(
                store.root(),
                Arc::clone(store),
                Arc::clone(&self.says),
                self.notifier.clone(),
            );
        }
        self.changes.picked(self.place()?.protocol);
        Ok(wire::Initialized {
            protocol: self.place()?.protocol,
            program: wire::ProgramInfo {
                id: "claude-code".parse().map_err(Error::invalid)?,
                kind: wire::Kind::Harness,
                release: env!("STEERY_PROGRAM_RELEASE").into(),
                label: "Claude Code".into(),
                short: "CC".into(),
                tint: Some("#c96a4a".into()),
                mark: Some(MARK.into()),
            },
            harness: Some(Box::new(info())),
            machine: None,
            settings: Vec::new(),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        use steery_sdk::params as given;
        match method {
            method::SETUP_PLAN => {
                let place = self.place()?;
                let root = place
                    .store
                    .as_ref()
                    .map_err(|why| steery_driver_common::outcome::unclassified(why.clone()))?
                    .root();
                result(setup::plan(&place.home, root, &place.config, given(params)?).await?)
            }
            method::NEEDS_GIVE => result(self.sign_ins.give(given(params)?).await?),
            method::SESSIONS_LIST => {
                let asked: wire::harness::List = given(params)?;
                let after = asked.after.clone();
                result(self.changes.answer(
                    after.as_deref(),
                    steery_driver_common::wire::sanitize_listed(self.store()?.list(asked)),
                ))
            }
            method::SESSIONS_LOCATE => result(steery_driver_common::wire::sanitize_located(
                self.store()?.locate(given(params)?)?,
            )),
            method::SESSIONS_READ => {
                let read = self.store()?.read(given(params)?)?;
                self.refusals.note(&read.events, quota::counts);
                result(read)
            }
            method::SESSIONS_FOLD => {
                let _: harness::Fold = given(params)?;
                Err(Error::refused(
                    steery_sdk::refusal::Word::SelectionUnsupported,
                    "Claude Code has no plugin door that sends its records",
                ))
            }
            method::MCP_LIST => {
                let place = self.place()?;
                result(mcp::list(
                    &place.home,
                    self.root()?,
                    &place.config,
                    given(params)?,
                ))
            }
            method::HOOK_READ => {
                let store = Arc::clone(self.shared()?);
                let read = given(params)?;
                result(blocking(move || hooks::read(&store, read)).await?)
            }
            method::HOOK_ANSWER => result(hooks::answer(given(params)?)?),
            method::HELD => result(drive::held(self.root()?, self.store()?, given(params)?)),
            method::IDLE => result(
                drive::idle(self.root()?, self.store()?, &self.listing, given(params)?).await,
            ),
            method::MODELS if !self.capacity()? => {
                let _: wire::Empty = given(params)?;
                let place = self.place()?;
                result(drive::models(&place.home, self.root()?).await)
            }
            method::QUOTA if !self.capacity()? => {
                let _: wire::Empty = given(params)?;
                result(quota::read(self.root()?, &self.refusals).await?)
            }
            method::CAPACITY if self.capacity()? => {
                let _: wire::Empty = given(params)?;
                result(drive::capacity(&self.place()?.home, self.root()?).await?)
            }
            method::START => result(drive::start(
                self.store()?,
                &self.place()?.config,
                given(params)?,
            )?),
            method::TURN_READ => {
                let read: harness::TurnRead = given(params)?;
                let line = read.line.clone();
                result(steery_driver_common::outcome::turn_line(
                    self.place()?.protocol,
                    &line,
                    turn::read(read),
                    None,
                    // Every model Claude Code runs is Anthropic's; `ended` names its id.
                    |_| steery_driver_common::outcome::Spent {
                        vendor: Some(drive::VENDOR.to_owned()),
                        ..Default::default()
                    },
                ))
            }
            method::STOP => {
                result(drive::stop(self.root()?, self.store()?, &self.says, given(params)?).await?)
            }
            method::RECEIPT_MARK => {
                result(drive::mark(self.root()?, self.store()?, given(params)?)?)
            }
            method::RECEIPT_FIND => result(drive::find(self.store()?, given(params)?)?),
            method::READER => result(drive::reader(given(params)?)?),
            method::TERMINAL => result(drive::terminal(
                &self.place()?.home,
                self.store()?,
                given(params)?,
            )?),
            method::SAY => result(live::say(self.store()?, &self.says, given(params)?).await?),
            method::PICK => {
                let _: harness::Pick = given(params)?;
                Err(Error::refused(
                    steery_sdk::refusal::Word::SelectionUnsupported,
                    "Claude Code's inbox always uses the model of the session",
                ))
            }
            // A reader's output is its answer whole: there is no `reader/read`.
            _ => Err(Error::Unknown),
        }
    }
}

/// Claude Code as Steery reads it.
fn info() -> wire::HarnessInfo {
    wire::HarnessInfo {
        levels: wire::Level::ALL.to_vec(),
        // The first release whose `claude --bg --resume <id>` goes on in conversation `<id>`
        // itself. 2.1.252 and older start a copy under a new session id with no note, for a
        // stopped job and a removed one alike, so every continue landed in a session nobody
        // asked for (`other-session`, Alis-Mac-mini on 2.1.220, 2026-12-19); 2.1.253 to
        // 2.1.256 were never published. Its `agents --json --all` also lists a background
        // session that has ended, which is how a turn is seen to end.
        minimum: Some(wire::Minimum {
            release: "2.1.257".into(),
            update: Some("claude update".into()),
        }),
        // What a person does at the machine, read on their phone: `/login` works only inside
        // an interactive `claude`, and read as Steery's own sign-out (Ali's first run,
        // #product Slack thread 2026-10-19). `claude auth login --help`: "Sign in to your
        // Anthropic account".
        sign_in: Some("run `claude auth login` in a terminal".into()),
        knowing: KNOWING.into(),
        taste: None,
        lines: wire::Lines::Agent,
        hosted: Default::default(),
        transcript: Some(TRANSCRIPT.into()),
        identity: wire::Identity {
            executables: vec!["claude".into()],
            package: Some("@anthropic-ai/claude-code".into()),
            session_variable: None,
            call_meta: None,
        },
        // Claude Code 2.1.280, read in its own code: a tool's description is kept to
        // `CLAUDE_CODE_MAX_MCP_DESCRIPTION_LENGTH` characters, 2,048 when unset, then
        // `… [truncated]`, so the escalation policies are said whole at its start.
        setup: wire::SetupFacts {
            skill: wire::SkillAt::Listed,
            cuts_tool_text: true,
            call_bound: None,
        },
        reader: Some(wire::ReaderFacts {
            sealed: wire::Sealed {
                tools: true,
                mcp: true,
                instructions: true,
                extensions: true,
                history: true,
            },
            // Claude Code's small model, by the alias Claude Code documents
            // (https://code.claude.com/docs/en/model-config): it resolves to the newest Haiku
            // the account's provider serves, whatever its settings name.
            known: vec!["haiku".into()],
            unnamed: true,
        }),
        facts: wire::HarnessFacts {
            // The driver sends no `sessions/touched`: the runtime sweeps its conversations.
            touches: false,
            by_file: false,
            // Claude Code resumes a conversation by its id from any folder.
            resumes_in_place: false,
            // `--resume` beside a live session is refused, but `--resume <id> --fork-session`
            // beside it starts its own copy under a new id, with `--bg` too (Claude Code
            // 2.1.316, 2026-10-31: forked beside a live background session, it answered with
            // the whole history in hand).
            forks_beside: true,
            // Resuming inside Steery's isolated `CLAUDE_CONFIG_DIR` reverts effort to
            // `medium` (and can drift `--model`) when flags are omitted, so the runtime must
            // re-assert both on every continue.
            keeps: wire::Keeps {
                model: false,
                thinking: false,
            },
            door: Some(harness::LiveDoor::Keeps),
            checks_idle: false,
            worktrees: true,
            acts: vec![
                harness::Act::Continue,
                harness::Act::Fork,
                harness::Act::New,
            ],
        },
        hooks: hooks::table(),
        bare: true,
        bare_tools: true,
        // `--bg` names its own session: Claude Code 2.1.334 says "--bg manages the session id;
        // ignoring --session-id", so `start`'s `session_key` goes to no harness.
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
            method::TERMINAL,
            method::SAY,
            method::PICK,
        ]),
    }
}

/// The folder Claude Code's own installer writes `claude` to, `~/.local/bin`, which a shell
/// that has not read its profile since may not have on `PATH`.
fn installer_folder() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/bin"))
}

/// Claude Code's executable: the newest copy on `PATH` or in its installer's folder.
pub(crate) fn binary() -> Option<PathBuf> {
    newest("claude", installer_folder().as_deref())
}

/// The file Claude Code keeps its state and its user- and local-scope MCP servers in:
/// `~/.claude.json`, or `.claude.json` inside the folder `CLAUDE_CONFIG_DIR` moves the root
/// to. It also keeps the account a login signed in (`oauthAccount`), so a login rewrites it.
pub(crate) fn state_file(home: &Path, root: &Path) -> PathBuf {
    if root == steery_driver_common::claude::default_root(home) {
        home.join(".claude.json")
    } else {
        root.join(".claude.json")
    }
}

/// A line for a person where `claude` is installed in more than one place here: which one
/// Steery runs and which it does not.
pub(crate) fn others_note(used: &Path) -> Option<String> {
    steery_driver_common::program::others_note("claude", "claude", installer_folder().as_deref(), used)
}

/// Claude Code's own installer, where `bash` and `curl` are here: its native build into
/// `~/.local/bin`. Where not, why, in one line.
pub(crate) fn install() -> Result<steery_sdk::wire::harness::Install, String> {
    if let Some(why) = steery_driver_common::program::lacks(&["bash", "curl"]) {
        return Err(format!("claude's installer {why}"));
    }
    let line = "curl -fsSL https://claude.ai/install.sh | bash";
    Ok(steery_sdk::wire::harness::Install {
        argv: vec!["bash".into(), "-c".into(), line.into()],
        about: format!(
            "Claude Code's own installer. It installs the native build into ~/.local/bin: {line}"
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    /// An executable script at `path`, written whole before it is made executable, so a
    /// test never runs one half written.
    pub fn stand_in(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let written = path.with_extension("new");
        std::fs::write(&written, script).unwrap();
        std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&written, path).unwrap();
    }

    #[test]
    fn claude_code_states_itself_as_the_protocol_checks() {
        for &protocol in steery_sdk::PROTOCOLS {
            let initialized = steery_sdk::wire::Initialized {
                protocol,
                program: steery_sdk::wire::ProgramInfo {
                    id: "claude-code".parse().unwrap(),
                    kind: steery_sdk::wire::Kind::Harness,
                    release: "0.1.0".into(),
                    label: "Claude Code".into(),
                    short: "CC".into(),
                    tint: Some("#c96a4a".into()),
                    mark: Some(super::MARK.into()),
                },
                harness: Some(Box::new(super::info())),
                machine: None,
                settings: Vec::new(),
            };
            initialized.check().unwrap();
            let said = initialized.said().unwrap();
            assert_eq!(said["harness"]["setup"]["skill"], "listed");
            assert_eq!(
                said["harness"].get("bare_tools").is_some(),
                protocol >= steery_sdk::BARE_TOOLS
            );
            assert_eq!(
                said["harness"].get("methods").is_some(),
                protocol >= steery_sdk::METHODS
            );
        }
    }

    #[test]
    fn bundle_spec_shields_agents_and_excludes_ambient_customizations() {
        let spec = super::bundle_spec();
        let shields: Vec<&str> = spec["mount"]["shield_home_paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(shields.contains(&".claude"));
        assert!(shields.contains(&".claude.json"));
        assert!(shields.contains(&".agents"));
        assert_eq!(spec["workspace_state"].as_bool(), Some(true));
        let history_dirs: Vec<&str> = spec["history_dirs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(history_dirs.contains(&"claude/projects"));
        assert!(history_dirs.contains(&"claude/sessions"));
        assert_eq!(
            spec["mount"]["host_dirs"]["claude"].as_str(),
            Some(".claude")
        );
        let state_globs: Vec<&str> = spec["mount"]["session_state_globs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(state_globs.contains(&"projects/"));
        assert!(state_globs.contains(&"sessions/"));
        for ambient in ["settings.json", "skills/", "hooks/", "CLAUDE.md", "mcp.json"] {
            assert!(
                !state_globs.contains(&ambient),
                "ambient {ambient} leaked into session_state_globs"
            );
        }
        let excludes: Vec<&str> = spec["mount"]["exclude_globs"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for glob in [
            "settings.json",
            "skills/",
            "prompts/",
            "plugins/",
            "CLAUDE.md",
            "AGENTS.md",
            "mcp.json",
            ".mcp.json",
        ] {
            assert!(excludes.contains(&glob), "missing exclude {glob}");
        }
        let scrubbed: Vec<&str> = spec["mount"]["scrub_env"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for var in [
            "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            "CLAUDE_KEY_FROM_STEERY",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_OAUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "ANTHROPIC_CUSTOM_HEADERS",
            "CLAUDE_CODE_USE_BEDROCK",
            "ANTHROPIC_BEDROCK_BASE_URL",
            "AWS_BEARER_TOKEN_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "ANTHROPIC_VERTEX_BASE_URL",
            "ANTHROPIC_VERTEX_PROJECT_ID",
            "CLOUD_ML_REGION",
            "CLAUDE_CODE_USE_FOUNDRY",
            "ANTHROPIC_FOUNDRY_API_KEY",
            "ANTHROPIC_FOUNDRY_BASE_URL",
            "ANTHROPIC_FOUNDRY_RESOURCE",
            "FOUNDRY_BASE_URL",
            "CLAUDE_CODE_CLIENT_CERT",
            "CLAUDE_CODE_CLIENT_KEY",
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_OMP_GATEWAY_URL",
            "STEERY_OMP_GATEWAY_HEADER",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_PI_GATEWAY_URL",
            "STEERY_PI_GATEWAY_HEADER",
        ] {
            assert!(
                scrubbed.contains(&var),
                "claude-code missing scrubbed env var {var}"
            );
        }
    }

    #[test]
    fn info_requires_runtime_to_reassert_model_and_thinking_on_continue() {
        let info = super::info();
        assert!(!info.facts.keeps.model);
        assert!(!info.facts.keeps.thinking);
    }
}
