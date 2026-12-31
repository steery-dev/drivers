//! Steery's drivers for the pi family, `omp` and `pi`, at observe, drive and
//! live. They read a harness's conversations from their transcripts, plan the entries that
//! set it up for Steery, read its moments, and say how to start, read and resume a turn. A
//! live conversation is reached through Steery's plugin door, which setup writes into the
//! harness and the runtime speaks directly: so a driver answers no live method.
//!
//! One library, two binaries: what tells the harnesses apart is [`Harness`], and every
//! module asks it.

mod calls;
mod drive;
mod events;
mod harness;
mod hooks;
mod mcp;
mod models;
mod omp_gateway;
mod pi_gateway;
mod quota;
mod setup;
mod sign_in;
mod transcripts;
mod tree;

use std::path::PathBuf;
use std::sync::OnceLock;

use serde_json::Value;
use steery_driver_common::signed::Known;
use steery_sdk::wire;
use steery_sdk::{Error, Program, method, result};

pub use harness::Harness;

/// Harness-specific profile, config, session, and model-override env vars scrubbed on bundled
/// or isolated `omp` and `pi` turns. Never includes `PI_CODING_AGENT_DIR`, which points at the
/// mounted bundle overlay itself.
const PI_FAMILY_SCRUB_ENV: &[&str] = &[
    "OMP_PROFILE",
    "PI_PROFILE",
    "PI_CONFIG_DIR",
    "PI_CODING_AGENT_SESSION_DIR",
    "PI_SMOL_MODEL",
    "PI_SLOW_MODEL",
    "PI_PLAN_MODEL",
];

/// Canonical list of host AI-provider keys, base-URL overrides, and pi-family config/profile env
/// vars scrubbed on bundled/isolated turns. Shared by `bundle_spec`, `exec_launch`,
/// `resolve_live_model`, and `bundle-probe` so overlay and runtime scrubbing never drift.
pub fn bundle_scrub_env() -> Vec<String> {
    steery_driver_common::isolation::multi_provider_scrub_env(PI_FAMILY_SCRUB_ENV)
}

/// Declarative encrypted AI bundle mount spec emitted by `<driver> bundle-spec`.
pub fn bundle_spec(harness: Harness) -> Value {
    use steery_driver_common::isolation::{exclude_globs, shield_home_paths};
    let scrub_env = bundle_scrub_env();

    match harness {
        Harness::Omp => serde_json::json!({
            "workspace_state": true,
            "history_dirs": ["omp/agent/sessions"],
            "description": "Isolated omp account & provider auth overlay via PI_CODING_AGENT_DIR.",
            "recommended_tier": "member",
            "recommended_lease_mode": "exclusive",
            "mount": {
                "env_dirs": {
                    "PI_CODING_AGENT_DIR": "omp/agent"
                },
                "host_dirs": {
                    "omp/agent": ".omp/agent"
                },
                // Shield `~/.omp/agent`, `~/.omp/secrets`, and `~/.omp/profiles` rather than all
                // of `~/.omp`: omp 19+ extracts and loads its compiled native addon from
                // `~/.omp/natives/<version>/`, which fails with EPERM if `~/.omp` itself is
                // denied by Seatbelt or bind-mounted over.
                "shield_home_paths": shield_home_paths(&[".omp/agent", ".omp/secrets", ".omp/profiles"]),
                "session_state_globs": ["sessions/"],
                "exclude_globs": exclude_globs(&[
                    "sessions/",
                    "logs/",
                    "*.jsonl",
                    "*.log",
                    "*.sqlite",
                    "*.sqlite-wal",
                    "*.sqlite-shm",
                    "*.db",
                    "*.db-wal",
                    "*.db-shm"
                ]),
                "scrub_env": scrub_env,
                "login_command": ["omp", "login"]
            }
        }),
        Harness::Pi => serde_json::json!({
            "workspace_state": true,
            "history_dirs": ["pi/agent/sessions"],
            "description": "Isolated pi coding agent account & auth overlay via PI_CODING_AGENT_DIR.",
            "recommended_tier": "member",
            "recommended_lease_mode": "exclusive",
            "mount": {
                "env_dirs": {
                    "PI_CODING_AGENT_DIR": "pi/agent"
                },
                "host_dirs": {
                    "pi/agent": ".pi/agent"
                },
                "shield_home_paths": shield_home_paths(&[".pi"]),
                "session_state_globs": ["sessions/"],
                "exclude_globs": exclude_globs(&[
                    "sessions/",
                    "logs/",
                    "settings.json",
                    "*.jsonl",
                    "*.log",
                    "*.sqlite",
                    "*.sqlite-wal",
                    "*.sqlite-shm",
                    "*.db",
                    "*.db-wal",
                    "*.db-shm"
                ]),
                "scrub_env": scrub_env,
                "login_command": ["pi"]
            }
        }),
    }
}

/// Serve the driver for `harness` on standard input and output, or print its declarative
/// encrypted AI bundle mount spec when invoked with `bundle-spec`.
pub async fn serve(harness: Harness) -> std::io::Result<()> {
    if std::env::args().nth(1).as_deref() == Some(drive::LAUNCH_MODE) {
        drive::exec_launch(harness, std::env::args().skip(2)).await;
    }
    if std::env::args().nth(1).as_deref() == Some("bundle-spec") {
        println!("{}", bundle_spec(harness));
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("bundle-probe") {
        let probe = match harness {
            Harness::Omp => match harness.binary() {
                Some(binary) => probe_omp_bundle(&binary).await,
                None => steery_driver_common::bundle_probe::BundleProbe::default(),
            },
            Harness::Pi => steery_driver_common::bundle_probe::BundleProbe::default(),
        };
        println!("{}", probe.to_json());
        return Ok(());
    }
    steery_sdk::serve(move |_notifier| Driver::new(harness)).await
}

/// Run `omp usage --json` inside a clean `0700` [`models::Private`] probe directory, scrubbing
/// host provider env vars whenever `PI_CODING_AGENT_DIR` points at a mounted bundle overlay.
async fn probe_omp_bundle(
    binary: &std::path::Path,
) -> steery_driver_common::bundle_probe::BundleProbe {
    use steery_driver_common::bundle_probe::{
        BundleProbe, PROBE_WITHIN, omp_report, parse_omp_usage,
    };
    use steery_driver_common::program::{ask_within, helper};

    let Ok(probe_dir) = models::Private::new() else {
        return BundleProbe::default();
    };
    let mut command = helper(binary);
    if std::env::var_os("PI_CODING_AGENT_DIR").is_some_and(|v| !v.is_empty()) {
        for var in bundle_scrub_env() {
            command.env_remove(&var);
        }
    }
    command.current_dir(&probe_dir.0);
    command.args(["usage", "--json"]);
    match ask_within(command, PROBE_WITHIN).await {
        Ok(answer) if answer.code == Some(0) => serde_json::from_slice::<Value>(&answer.stdout)
            .map(|val| {
                let mut probe = parse_omp_usage(&val);
                if let Some(report) = omp_report(&val) {
                    for group in quota::from_report(report, &[]) {
                        probe.add_quota_group(group);
                    }
                }
                probe
            })
            .unwrap_or_default(),
        _ => BundleProbe::default(),
    }
}

/// The driver: the harness it speaks for, where that keeps everything, from
/// `initialize`, the models it listed last, the sign-in it started that waits for its
/// person, the listings it answered, to answer the next with only what changed, and the
/// newest refusal for quota that it read in a conversation ([`quota`]).
struct Driver {
    harness: Harness,
    place: OnceLock<Place>,
    catalog: models::Catalog,
    /// The last answer of the ask whether the harness lists no model, for the plan's need.
    listed_none: Known,
    sign_ins: sign_in::SignIns,
    changes: steery_sdk::listing::Changes,
    refusals: steery_driver_common::quota::Refusals,
}

/// The protocol the driver picked, the person's home, the runtime's config folder, and the
/// harness's conversations under its agent folder, or why there is none.
struct Place {
    protocol: u32,
    home: PathBuf,
    config: PathBuf,
    store: Result<transcripts::Store, String>,
}

impl Driver {
    fn new(harness: Harness) -> Self {
        Self {
            harness,
            place: OnceLock::new(),
            catalog: models::Catalog::default(),
            listed_none: Known::new(),
            sign_ins: sign_in::SignIns::default(),
            changes: steery_sdk::listing::Changes::default(),
            refusals: steery_driver_common::quota::Refusals::default(),
        }
    }

    fn place(&self) -> Result<&Place, Error> {
        self.place
            .get()
            .ok_or_else(|| Error::invalid("`initialize` must come first"))
    }

    fn store(&self) -> Result<&transcripts::Store, Error> {
        self.place()?
            .store
            .as_ref()
            .map_err(|why| steery_driver_common::outcome::unclassified(why.clone()))
    }

    /// Whether the protocol picked asks `capacity` in place of `models` and `quota`.
    fn capacity(&self) -> Result<bool, Error> {
        Ok(steery_driver_common::program::capacity(
            self.place()?.protocol,
        ))
    }
}

impl Program for Driver {
    fn initialize(
        &self,
        params: &wire::InitializeParams,
        protocol: u32,
    ) -> Result<wire::Initialized, Error> {
        let harness = self.harness;
        let _ = self.place.set(Place {
            protocol,
            home: params.home.clone(),
            config: params.config.clone(),
            store: harness.root(&params.home).map(|root| {
                let chosen = std::env::var_os("PI_CODING_AGENT_SESSION_DIR")
                    .filter(|dir| !dir.is_empty())
                    .map(PathBuf::from);
                transcripts::Store::new(harness, &params.home, root, chosen)
                    .with_workspaces(&params.config)
            }),
        });
        self.changes.picked(self.place()?.protocol);
        if let Ok(store) = self.store() {
            // The harness lists its models from its models file, so the gateway sync comes
            // first. A file that cannot take the gateway is said in the plan.
            let root = store.root().to_owned();
            let catalog = self.catalog.clone();
            tokio::spawn(async move {
                match harness {
                    Harness::Omp => {
                        let _ = omp_gateway::sync(harness, &root).await;
                    }
                    Harness::Pi => {
                        let _ = pi_gateway::sync(harness, &root).await;
                    }
                }
                catalog.warm(harness, &root);
            });
        }
        Ok(wire::Initialized {
            protocol: self.place()?.protocol,
            program: wire::ProgramInfo {
                id: harness.id().parse().map_err(Error::invalid)?,
                kind: wire::Kind::Harness,
                release: env!("STEERY_PROGRAM_RELEASE").into(),
                label: harness.label().into(),
                short: harness.short().into(),
                tint: Some(harness.tint().into()),
                mark: None,
            },
            harness: Some(Box::new(harness.info())),
            machine: None,
            settings: Vec::new(),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, Error> {
        let harness = self.harness;
        match method {
            method::SETUP_PLAN => {
                let place = self.place()?;
                let asked: wire::harness::Setup = steery_sdk::params(params)?;
                let asking = asked.ask.iter().any(|id| id == sign_in::NEED);
                // The gateway's provider is in the harness's models file before it is asked what it lists.
                let unsynced = match self.store() {
                    Ok(store) => match harness {
                        Harness::Omp => omp_gateway::sync(harness, store.root()).await.err(),
                        Harness::Pi => pi_gateway::sync(harness, store.root()).await.err(),
                    },
                    Err(_) => None,
                };
                // Whether the harness lists no model, asked beside the plan.
                let lacking = async {
                    match self.store() {
                        Ok(store) => lacks(
                            &self.listed_none,
                            self.catalog.none(harness, store.root()).await,
                        ),
                        Err(_) => false,
                    }
                };
                let (planned, lacking) = tokio::join!(
                    setup::plan(harness, &place.home, &place.config, asked),
                    lacking,
                );
                let mut planned = planned?;
                planned.notes.extend(unsynced.map(|why| {
                    format!(
                        "Steery could not add your company's gateway to {}: {why}.",
                        harness.label()
                    )
                }));
                if planned.found.is_some() {
                    planned
                        .needs
                        .extend(sign_in::sign_in_need(harness, lacking, asking));
                }
                result(planned)
            }
            method::NEEDS_GIVE => {
                let given = self
                    .sign_ins
                    .give(harness, steery_sdk::params(params)?)
                    .await?;
                // The sign-in is done: the next ask with no answer plans no need again.
                if matches!(given, wire::harness::Given::Done { .. }) {
                    self.listed_none.forget();
                }
                result(given)
            }
            method::SESSIONS_LIST => {
                let asked: wire::harness::List = steery_sdk::params(params)?;
                let after = asked.after.clone();
                result(self.changes.answer(
                    after.as_deref(),
                    steery_driver_common::wire::sanitize_listed(self.store()?.list(asked)),
                ))
            }
            method::SESSIONS_LOCATE => result(steery_driver_common::wire::sanitize_located(
                self.store()?.locate(steery_sdk::params(params)?)?,
            )),
            method::SESSIONS_READ => {
                let read = self.store()?.read(steery_sdk::params(params)?)?;
                self.refusals
                    .note(&read.events, steery_driver_common::quota::is_quota);
                result(read)
            }
            method::SESSIONS_FOLD => {
                let fold = self.store()?.fold(steery_sdk::params(params)?)?;
                self.refusals
                    .note(&fold.events, steery_driver_common::quota::is_quota);
                result(fold)
            }
            method::HOOK_READ => result(hooks::read(self.store()?, steery_sdk::params(params)?)?),
            method::MCP_LIST => result(mcp::list(
                harness,
                self.store()?.root(),
                &self.place()?.config,
                steery_sdk::params(params)?,
            )),
            method::HELD => result(drive::held(self.store()?, steery_sdk::params(params)?)),
            method::IDLE => result(drive::idle(self.store()?, steery_sdk::params(params)?)),
            method::MODELS if !self.capacity()? => {
                let _: wire::Empty = steery_sdk::params(params)?;
                let place = self.place()?;
                let root = self.store()?.root();
                match harness {
                    Harness::Omp => {
                        let _ = omp_gateway::sync(harness, root).await;
                    }
                    Harness::Pi => {
                        let _ = pi_gateway::sync(harness, root).await;
                    }
                }
                result(self.catalog.list(harness, &place.home, root).await?)
            }
            method::QUOTA if !self.capacity()? => {
                let _: wire::Empty = steery_sdk::params(params)?;
                result(
                    quota::read(harness, self.store()?.root(), &self.catalog, &self.refusals)
                        .await?,
                )
            }
            method::CAPACITY if self.capacity()? => {
                let _: wire::Empty = steery_sdk::params(params)?;
                let place = self.place()?;
                result(
                    quota::capacity(harness, &place.home, self.store()?.root(), &self.catalog)
                        .await?,
                )
            }
            method::START => {
                let place = self.place()?;
                result(
                    drive::start(
                        &place.home,
                        &place.config,
                        self.store()?,
                        &self.catalog,
                        steery_sdk::params(params)?,
                    )
                    .await?,
                )
            }
            method::TURN_READ => {
                let read: wire::harness::TurnRead = steery_sdk::params(params)?;
                let line = read.line.clone();
                result(steery_driver_common::outcome::turn_line(
                    self.place()?.protocol,
                    &line,
                    drive::read(harness, read),
                    None,
                    // A kept turn's lines are its standard error alone, which names no model.
                    |_| steery_driver_common::outcome::Spent::default(),
                ))
            }
            method::RECEIPT_MARK => {
                result(drive::mark(self.store()?, steery_sdk::params(params)?)?)
            }
            method::RECEIPT_FIND => {
                result(drive::find(self.store()?, steery_sdk::params(params)?)?)
            }
            method::READER => result(drive::reader(harness, steery_sdk::params(params)?)?),
            method::TERMINAL => result(drive::terminal(
                &self.place()?.home,
                self.store()?,
                steery_sdk::params(params)?,
            )?),
            // The moments come over the plugin door, so no hook is a command to answer;
            // `stop`, `say` and `pick` are the door's, which the runtime speaks
            // itself; a reader's output is its answer whole.
            _ => Err(Error::Unknown),
        }
    }
}

/// Whether the plan names the sign-in need, with the answer `now` of the ask whether the
/// harness lists no model: the steady answer says it lists none. An ask with no answer uses
/// the last answer it gave.
fn lacks(known: &Known, now: Option<bool>) -> bool {
    known.steady(now) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ask_with_no_answer_keeps_the_last_answer_for_the_need() {
        let known = Known::new();
        let planned = [Some(true), None, None, Some(false), None].map(|ask| lacks(&known, ask));
        assert_eq!(planned, [true, true, true, false, false]);
        assert!(!lacks(&Known::new(), None));
    }

    #[test]
    fn bundle_specs_shield_agents_and_exclude_ambient_customizations() {
        for harness in [Harness::Omp, Harness::Pi] {
            let spec = bundle_spec(harness);
            let shields: Vec<&str> = spec["mount"]["shield_home_paths"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert!(
                shields.contains(&".agents"),
                "{harness:?} missing .agents shield"
            );
            assert_eq!(
                spec["workspace_state"].as_bool(),
                Some(true),
                "{harness:?} must enable workspace_state"
            );
            let history_dirs: Vec<&str> = spec["history_dirs"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let expected_history = match harness {
                Harness::Omp => "omp/agent/sessions",
                Harness::Pi => "pi/agent/sessions",
            };
            let (overlay_key, expected_host) = match harness {
                Harness::Omp => ("omp/agent", ".omp/agent"),
                Harness::Pi => ("pi/agent", ".pi/agent"),
            };
            assert_eq!(
                spec["mount"]["host_dirs"][overlay_key].as_str(),
                Some(expected_host),
                "{harness:?} must declare explicit host_dirs"
            );
            let state_globs: Vec<&str> = spec["mount"]["session_state_globs"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(state_globs, vec!["sessions/"]);
            assert!(
                history_dirs.contains(&expected_history),
                "{harness:?} missing history_dirs entry {expected_history}: {history_dirs:?}"
            );
            if harness == Harness::Omp {
                assert!(
                    shields.contains(&".omp/agent"),
                    "omp must shield .omp/agent"
                );
                assert!(
                    !shields.contains(&".omp"),
                    "omp must not shield all of .omp or pi_natives extraction hits EPERM"
                );
                assert!(
                    spec["mount"]["env_dirs"].get("PI_CONFIG_DIR").is_none(),
                    "omp treats PI_CONFIG_DIR as a relative name under HOME, not an absolute path"
                );
                assert_eq!(
                    spec["mount"]["env_dirs"]["PI_CODING_AGENT_DIR"].as_str(),
                    Some("omp/agent")
                );
            }
            let excludes: Vec<&str> = spec["mount"]["exclude_globs"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            for glob in [
                "skills/",
                "prompts/",
                "extensions/",
                "AGENTS.md",
                "mcp.json",
                ".mcp.json",
            ] {
                assert!(
                    excludes.contains(&glob),
                    "{harness:?} missing exclude {glob}"
                );
            }
            let scrubbed: Vec<&str> = spec["mount"]["scrub_env"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            let canonical = bundle_scrub_env();
            assert_eq!(
                scrubbed,
                canonical.iter().map(String::as_str).collect::<Vec<_>>(),
                "{harness:?} scrub_env must match canonical bundle_scrub_env()"
            );
            for required in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_OAUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "GEMINI_API_KEY",
                "GOOGLE_API_KEY",
                "GOOGLE_APPLICATION_CREDENTIALS",
                "STEERY_OMP_GATEWAY_KEY",
                "STEERY_OMP_GATEWAY_URL",
                "STEERY_OMP_GATEWAY_HEADER",
                "STEERY_PI_GATEWAY_KEY",
                "STEERY_PI_GATEWAY_URL",
                "STEERY_PI_GATEWAY_HEADER",
                "OPENROUTER_API_KEY",
                "XAI_API_KEY",
                "AZURE_OPENAI_API_KEY",
                "GROQ_API_KEY",
                "CEREBRAS_API_KEY",
                "MISTRAL_API_KEY",
                "PI_CONFIG_DIR",
                "PI_CODING_AGENT_SESSION_DIR",
                "OMP_PROFILE",
                "PI_PROFILE",
            ] {
                assert!(
                    scrubbed.contains(&required),
                    "{harness:?} missing scrub_env entry {required}"
                );
            }
            assert!(
                !scrubbed.contains(&"PI_CODING_AGENT_DIR"),
                "{harness:?} must not scrub PI_CODING_AGENT_DIR"
            );
        }
    }

    #[tokio::test]
    async fn omp_bundle_probe_runs_in_confined_private_0700_probe_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("omp-bundle-probe-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cwd_log = dir.join("cwd.log");
        let mode_log = dir.join("mode.log");
        let fake_omp = dir.join("fake-omp");
        std::fs::write(
            &fake_omp,
            format!(
                "#!/bin/sh\n\
                 pwd -P >> {cwd_log:?}\n\
                 stat -f '%Lp' . >> {mode_log:?} 2>/dev/null || stat -c '%a' . >> {mode_log:?}\n\
                 printf '{{}}\\n'\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let caller_cwd = std::env::current_dir()
            .unwrap()
            .canonicalize()
            .unwrap();
        let _probe = super::probe_omp_bundle(&fake_omp).await;

        let probe_cwd = std::path::PathBuf::from(std::fs::read_to_string(&cwd_log).unwrap().trim());
        assert_ne!(
            probe_cwd, caller_cwd,
            "omp bundle-probe must not run in caller cwd"
        );
        assert!(
            probe_cwd
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("steery-pi-")),
            "expected Private probe dir, got {}",
            probe_cwd.display()
        );
        assert_eq!(std::fs::read_to_string(&mode_log).unwrap().trim(), "700");
        assert!(
            !probe_cwd.exists(),
            "Private probe dir must be removed after bundle-probe returns"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
