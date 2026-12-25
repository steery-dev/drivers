//! End-to-end wire conformance test for protocol 28 (`steery_sdk::LIVE_CALL_DETAILS`):
//! verifies that a `Program` inheriting the default `Program::protocols()` (`steery_sdk::PROTOCOLS`)
//! negotiates protocol 28, refuses retired pre-v25 offers with `NoCommonProtocol`, and preserves
//! all 8 `LiveCall`/`LiveChild` detail fields through `Notifier::notify` over the real JSON-RPC
//! stdio wire (while still stripping them when protocol 27 is negotiated).

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::{CallError, Client};
use steery_sdk::wire::harness::{Group, LiveCall, LiveChild, LiveState, SessionChanged};
use steery_sdk::{Error, Notifier, Program, method, result, wire};

const SERVE_FLAG: &str = "--serve-probe";

struct ProbeProgram {
    notifier: Notifier,
}

impl ProbeProgram {
    fn new(notifier: Notifier) -> Self {
        Self { notifier }
    }
}

impl Program for ProbeProgram {
    // Inherit `Program::protocols()` (`steery_sdk::PROTOCOLS`) without override.
    fn initialize(
        &self,
        _params: &wire::InitializeParams,
        protocol: u32,
    ) -> Result<wire::Initialized, Error> {
        Ok(wire::Initialized {
            protocol,
            program: wire::ProgramInfo {
                id: "probe".parse().map_err(Error::invalid)?,
                kind: wire::Kind::Harness,
                release: "0.0.0".into(),
                label: "Probe".into(),
                short: "Pr".into(),
                tint: None,
                mark: None,
            },
            harness: Some(Box::new(wire::HarnessInfo {
                levels: vec![wire::Level::Observe],
                minimum: None,
                sign_in: None,
                knowing: "probe".into(),
                taste: None,
                lines: wire::Lines::Agent,
                hosted: Default::default(),
                transcript: None,
                identity: wire::Identity {
                    executables: vec!["probe".into()],
                    package: None,
                    session_variable: None,
                    call_meta: None,
                },
                setup: wire::SetupFacts {
                    skill: wire::SkillAt::Listed,
                    cuts_tool_text: false,
                    call_bound: None,
                },
                reader: None,
                facts: wire::HarnessFacts {
                    touches: false,
                    by_file: false,
                    resumes_in_place: false,
                    forks_beside: false,
                    keeps: wire::Keeps {
                        model: false,
                        thinking: false,
                    },
                    door: None,
                    checks_idle: false,
                    worktrees: false,
                    acts: Vec::new(),
                },
                hooks: Vec::new(),
                bare: true,
                bare_tools: true,
                preset: false,
                methods: steery_driver_common::capacity::methods(&[
                    method::OUTCOME,
                    method::SETUP_PLAN,
                    method::SESSIONS_LIST,
                    method::SESSIONS_LOCATE,
                    method::MCP_LIST,
                    method::CAPACITY,
                ]),
            })),
            machine: None,
            settings: Vec::new(),
        })
    }

    async fn call(&self, method_name: &str, _params: Value) -> Result<Value, Error> {
        if method_name == method::MCP_LIST {
            let state = LiveState {
                calls: vec![LiveCall {
                    id: "c1".into(),
                    tool: "run_command".into(),
                    since: 1_700_000_000_000,
                    group: Some(Group::Shell),
                    server: Some("steery".into()),
                    detail: Some("cargo test --locked".into()),
                    about: Some("Run workspace tests".into()),
                    output: Some("test ok".into()),
                    output_at: Some(1_700_000_000_500),
                    children: vec![LiveChild {
                        id: "ch1".into(),
                        tool: "read_file".into(),
                        detail: Some("common/src/program.rs".into()),
                        about: Some("Inspect protocol helpers".into()),
                    }],
                    jobs: Vec::new(),
                }],
                ..LiveState::default()
            };
            let params = serde_json::to_value(SessionChanged {
                external_id: "sess-p28".into(),
                state,
            })
            .map_err(|e| Error::Invalid(e.to_string()))?;
            self.notifier.notify(method::SESSION_CHANGED, params);
            return result(json!({"servers": [], "complete": true, "watch": []}));
        }
        Err(Error::Unknown)
    }
}

fn offer(protocol: Vec<u32>) -> wire::InitializeParams {
    wire::InitializeParams {
        protocol,
        runtime: wire::Runtime {
            release: "7.1.870".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        home: PathBuf::from("/tmp"),
        config: PathBuf::from("/tmp/.config/steery"),
        settings: Default::default(),
        methods: Some(method::spoken()),
    }
}

async fn run_checks() {
    let exe = std::env::current_exe().expect("current_exe");

    // 1. Default `Program::protocols()` negotiates protocol 28 and preserves all 8
    //    `LIVE_CALL_DETAILS` fields through `Notifier::notify`.
    let client = Client::spawn(&exe, &[SERVE_FLAG.into()], None)
        .await
        .expect("spawn probe");
    let mut notes = client.notifications().expect("notifications receiver");
    let initialized = client
        .initialize(&offer(steery_sdk::PROTOCOLS.to_vec()))
        .await
        .expect("initialize at 28");
    assert_eq!(initialized.protocol, steery_sdk::LIVE_CALL_DETAILS);
    assert_eq!(client.protocol(), Some(steery_sdk::LIVE_CALL_DETAILS));

    let _ = client
        .call(method::MCP_LIST, json!({}), Duration::from_secs(5))
        .await
        .expect("trigger notify");
    let note = tokio::time::timeout(Duration::from_secs(5), notes.recv())
        .await
        .expect("notification before timeout")
        .expect("notification present");
    assert_eq!(note.method, method::SESSION_CHANGED);
    assert_eq!(
        wire::check_said(
            steery_sdk::LIVE_CALL_DETAILS,
            method::SESSION_CHANGED,
            &note.params,
        ),
        Ok(())
    );
    let call = &note.params["state"]["calls"][0];
    assert_eq!(call["group"], "shell");
    assert_eq!(call["server"], "steery");
    assert_eq!(call["detail"], "cargo test --locked");
    assert_eq!(call["about"], "Run workspace tests");
    assert_eq!(call["output"], "test ok");
    assert_eq!(call["output_at"], 1_700_000_000_500u64);
    let child = &call["children"][0];
    assert_eq!(child["detail"], "common/src/program.rs");
    assert_eq!(child["about"], "Inspect protocol helpers");
    client.shutdown().await.expect("shutdown 28");

    // 2. Negotiating protocol 27 strips all 8 `LIVE_CALL_DETAILS` fields on the wire.
    let client_27 = Client::spawn(&exe, &[SERVE_FLAG.into()], None)
        .await
        .expect("spawn probe 27");
    let mut notes_27 = client_27.notifications().expect("notifications 27");
    let init_27 = client_27
        .initialize(&offer(vec![27]))
        .await
        .expect("initialize at 27");
    assert_eq!(init_27.protocol, 27);
    let _ = client_27
        .call(method::MCP_LIST, json!({}), Duration::from_secs(5))
        .await
        .expect("trigger notify 27");
    let note_27 = tokio::time::timeout(Duration::from_secs(5), notes_27.recv())
        .await
        .expect("notification 27 before timeout")
        .expect("notification 27 present");
    assert_eq!(note_27.method, method::SESSION_CHANGED);
    assert_eq!(
        wire::check_said(27, method::SESSION_CHANGED, &note_27.params),
        Ok(())
    );
    let call_27 = &note_27.params["state"]["calls"][0];
    assert_eq!(call_27["tool"], "run_command");
    for field in ["group", "server", "detail", "about", "output", "output_at"] {
        assert!(
            call_27.get(field).is_none(),
            "protocol 27 must strip LiveCall.{field}: {call_27}"
        );
    }
    let child_27 = &call_27["children"][0];
    assert_eq!(child_27["tool"], "read_file");
    for field in ["detail", "about"] {
        assert!(
            child_27.get(field).is_none(),
            "protocol 27 must strip LiveChild.{field}: {child_27}"
        );
    }
    client_27.shutdown().await.expect("shutdown 27");

    // 3. Retired pre-v25 offers fail with `NoCommonProtocol` reporting `steery_sdk::PROTOCOLS`.
    let old = Client::spawn(&exe, &[SERVE_FLAG.into()], None)
        .await
        .expect("spawn probe old");
    let refused = old.initialize(&offer(vec![24])).await;
    match refused {
        Err(CallError::NoCommonProtocol(speaks)) => {
            assert_eq!(speaks.protocols, steery_sdk::PROTOCOLS);
        }
        other => panic!("expected NoCommonProtocol, got {other:?}"),
    }
    old.shutdown().await.expect("shutdown old");
}

fn main() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    if std::env::args().any(|arg| arg == SERVE_FLAG) {
        runtime
            .block_on(steery_sdk::serve(ProbeProgram::new))
            .expect("serve probe");
        return;
    }
    runtime.block_on(run_checks());
}
