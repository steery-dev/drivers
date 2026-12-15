//! The driver, run as the runtime runs it, over standard input and output: against a
//! transcript the canvas's contract describes (`fixtures/sessions`), a finished turn with
//! both voices' lines and tokens, then one that failed on a usage limit; and its own turn
//! mode, the canvas's harness, against a mock of the Messages API on loopback, and against
//! a stand-in for Google's Gemini API on a Google key.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use steery_sdk::client::{CallError, Client};
use steery_sdk::refusal::{Layer, Word};
use steery_sdk::{method, wire};

const FIXTURE: &str = "019ac4a0-1000-7000-8000-000000000001";

/// A home whose canvas folder holds the fixture.
fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("steery-canvas-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let sessions = canvas_home(&home).join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::copy(fixture(), sessions.join(format!("{FIXTURE}.jsonl"))).unwrap();
    home
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/sessions")
        .join(format!("{FIXTURE}.jsonl"))
}

fn canvas_home(home: &Path) -> PathBuf {
    home.join("canvas")
}

/// `HOME`, a `PATH` with no Claude Code, `CANVAS_HOME`, and the variables of `claude`.
fn environment(home: &Path, claude: &[(String, String)]) -> Vec<(String, String)> {
    let mut environment = vec![
        ("HOME".into(), home.display().to_string()),
        ("PATH".into(), "/usr/bin:/bin".into()),
        (
            "CANVAS_HOME".into(),
            canvas_home(home).display().to_string(),
        ),
    ];
    environment.extend(claude.iter().cloned());
    environment
}

/// The driver, in [`environment`], initialized.
async fn start(home: &Path, claude: &[(String, String)]) -> Client {
    let mut argv = vec!["-i".to_owned()];
    argv.extend(
        environment(home, claude)
            .into_iter()
            .map(|(k, v)| format!("{k}={v}")),
    );
    argv.push(env!("CARGO_BIN_EXE_steery-driver-canvas").into());
    let client = Client::spawn(Path::new("/usr/bin/env"), &argv, None)
        .await
        .unwrap();
    let offered = wire::InitializeParams {
        protocol: vec![23, 24, 25, 26, 27],
        runtime: wire::Runtime {
            release: "7.0.0".into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        },
        home: home.to_owned(),
        config: home.join(".config/steery"),
        settings: Default::default(),
        methods: None,
    };
    let initialized = client.initialize(&offered).await.unwrap();
    assert_eq!(initialized.protocol, 27);
    let harness = initialized.harness.unwrap();
    assert_eq!(harness.levels.last(), Some(&wire::Level::Live));
    assert_eq!(harness.facts.door, Some(wire::harness::LiveDoor::Plugin));
    client
}

async fn call(client: &Client, method: &str, params: Value) -> Result<Value, CallError> {
    client.call(method, params, Duration::from_secs(30)).await
}

fn kinds(read: &Value) -> Vec<&str> {
    read["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

fn of_type<'a>(read: &'a Value, kind: &str) -> Vec<&'a Value> {
    read["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == kind)
        .collect()
}

/// The fixture is listed with its session record's title and folder, and reads as two
/// turns: the person's words, each stroke line as the agent's words of its model call, the
/// plotter's model, both calls' tokens, and the failed turn's kind and line. The door's
/// records fold to the same events, one sent as its id alone read from the transcript, and a
/// read goes on from the fold's cursor. A cursor read gives only what was appended. The
/// `.pid` file says who holds the session, and `idle` how its last turn ended.
#[tokio::test]
async fn canvas_lists_reads_and_holds_its_sessions() {
    let home = home("sessions");
    let driver = start(&home, &[]).await;

    let listed = call(&driver, method::SESSIONS_LIST, json!({"transcripts": []}))
        .await
        .unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "{listed}");
    assert_eq!(sessions[0]["external_id"], FIXTURE);
    assert_eq!(sessions[0]["title"], "Sketch the login flow");
    assert_eq!(sessions[0]["cwd"], "/tmp/canvas-project");

    let read = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": FIXTURE}),
    )
    .await
    .unwrap();
    assert_eq!(read["whole"], true);
    assert_eq!(
        kinds(&read),
        [
            "turn_began",
            "words",
            "words",
            "tokens",
            "words",
            "words",
            "model",
            "tokens",
            "turn_ended",
            "turn_began",
            "words",
            "turn_ended"
        ],
        "{read}"
    );
    let words: Vec<(&str, &str)> = of_type(&read, "words")
        .iter()
        .map(|w| (w["voice"].as_str().unwrap(), w["text"].as_str().unwrap()))
        .collect();
    assert_eq!(words[0], ("person", "Sketch the login flow"));
    assert_eq!(words[3], ("agent", "reply \"Drew the login flow.\""));
    assert_eq!(
        of_type(&read, "words")[3]["message"],
        "019ac4a0-1000-7000-8000-0000000000t1/plotter"
    );
    assert_eq!(of_type(&read, "model")[0]["model"], "claude-sonnet-5-5");
    let tokens = of_type(&read, "tokens");
    assert_eq!(
        (&tokens[1]["input"], &tokens[1]["cached"]),
        (&json!(1800), &json!(1200))
    );
    assert_eq!(
        tokens[1]["response"],
        "019ac4a0-1000-7000-8000-000000000a08"
    );
    let ended = of_type(&read, "turn_ended");
    assert_eq!(ended[0]["state"], "finished");
    assert_eq!(ended[0]["turn"], "019ac4a0-1000-7000-8000-0000000000t1");
    assert_eq!(ended[1]["failure"]["kind"], "rate_limit");
    assert_eq!(ended[1]["failure"]["service"], true);
    assert_eq!(
        ended[1]["failure"]["line"],
        "Claude's usage limit is reached until 15:00"
    );
    assert_eq!(read["after"], "019ac4a0-1000-7000-8000-000000000a0c");

    let records: Vec<Value> = std::fs::read_to_string(fixture())
        .unwrap()
        .lines()
        .map(|line| {
            let value: Value = serde_json::from_str(line).unwrap();
            json!({"id": value["id"], "value": value})
        })
        .collect();
    let first = call(
        &driver,
        method::SESSIONS_FOLD,
        json!({"external_id": FIXTURE, "records": records[..5], "quiet": 0}),
    )
    .await
    .unwrap();
    assert_eq!(first["consumed"], 5);
    let mut rest = records[5..].to_vec();
    rest[0] = json!({"id": rest[0]["id"]});
    let second = call(
        &driver,
        method::SESSIONS_FOLD,
        json!({"external_id": FIXTURE, "cursor": first["cursor"], "records": rest, "quiet": 0}),
    )
    .await
    .unwrap();
    assert_eq!(second["consumed"], 7);
    let mut folded = first["events"].as_array().unwrap().clone();
    folded.extend(second["events"].as_array().unwrap().iter().cloned());
    assert_eq!(
        json!(folded),
        read["events"],
        "a fold gives what a read gives"
    );
    let after_fold = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": FIXTURE, "cursor": second["cursor"]}),
    )
    .await
    .unwrap();
    assert_eq!(after_fold["events"], json!([]), "{after_fold}");

    let again = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": FIXTURE, "cursor": read["cursor"]}),
    )
    .await
    .unwrap();
    assert_eq!(again["events"], json!([]));
    let path = canvas_home(&home).join(format!("sessions/{FIXTURE}.jsonl"));
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("{\"id\":\"x1\",\"at\":\"2026-11-27T10:06:00Z\",\"kind\":\"turn_began\",\"turn\":\"t3\"}\n{\"id\":\"x2\",");
    std::fs::write(&path, &text).unwrap();
    let read_on = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": FIXTURE, "cursor": second["cursor"]}),
    )
    .await
    .unwrap();
    assert_eq!(
        kinds(&read_on),
        ["turn_began"],
        "a read goes on from a fold"
    );
    let appended = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": FIXTURE, "cursor": read["cursor"]}),
    )
    .await
    .unwrap();
    assert_eq!(appended["reset"], false);
    assert_eq!(
        kinds(&appended),
        ["turn_began"],
        "a half-written record waits"
    );

    let held = call(&driver, method::HELD, json!({"external_id": FIXTURE}))
        .await
        .unwrap();
    assert!(
        held["nobody"]["proof"].as_str().unwrap().contains("absent"),
        "{held}"
    );
    let idle = call(&driver, method::IDLE, json!({"external_id": FIXTURE}))
        .await
        .unwrap();
    assert_eq!(idle["sample"]["state"], "interrupted", "{idle}");

    let pid = canvas_home(&home).join(format!("sessions/{FIXTURE}.pid"));
    std::fs::write(&pid, std::process::id().to_string()).unwrap();
    let held = call(&driver, method::HELD, json!({"external_id": FIXTURE}))
        .await
        .unwrap();
    assert_eq!(held["person"]["stop"]["process"]["pid"], std::process::id());
    assert_eq!(held["person"]["stop"]["process"]["certain"], true);
    let idle = call(&driver, method::IDLE, json!({"external_id": FIXTURE}))
        .await
        .unwrap();
    assert_eq!(idle["sample"]["state"], "running", "{idle}");

    let gone = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": "nope"}),
    )
    .await;
    assert!(
        matches!(&gone, Err(CallError::Refused(outcome)) if outcome.word == Word::Gone),
        "{gone:?}"
    );
}

/// `models` and `setup/plan` against a mock of the Messages API, as a gateway
/// (`ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`): signed in, the plotter's model alone, the
/// driver itself found, and the door written to `steery.json`. A start that names the listed
/// model runs as Steery sends it; one that names another model is refused. A new turn runs
/// this driver's own turn mode on the words: it names the session, sends the sketcher the
/// words alone and the plotter the sketch's lines, prints each line of both voices in order
/// (comments and blank lines left out) and each call's tokens, and ends `finished`; its
/// transcript holds the same records, and `turn/read` gives the events `sessions/read`
/// gives. A continue names the session, and the receipt finds the delivery marker only after
/// the mark. A key the gateway refuses ends a turn `failed`, kind `sign_in`, and plans the
/// sign-in need with the gateway's words.
#[tokio::test]
async fn canvas_draws_a_turn_on_claude_and_continues_it() {
    let home = home("drive");
    let mock = Mock::start();
    let signed = mock.environment("good");
    let driver = start(&home, &signed).await;
    let cwd = home.join("project");
    std::fs::create_dir_all(&cwd).unwrap();

    // Capacity: the plotter's model, Anthropic's by its own id, and one identity, signed in,
    // that counts nothing: no account, no bucket, so nothing reads `ok`.
    let capacity = call(&driver, method::CAPACITY, json!({})).await.unwrap();
    assert_eq!(
        capacity["models"],
        json!([{"model": "claude-sonnet-5-5",
                "label": "claude-sonnet-5-5 (claude-haiku-5-5 sketches)",
                "vendor": "anthropic", "vendor_model": "claude-sonnet-5-5", "levels": [],
                "reach": "reached"}]),
        "{capacity}"
    );
    assert_eq!(
        capacity["identities"],
        json!([{"vendor": "anthropic", "account": null, "signed_in": "yes", "buckets": []}]),
        "{capacity}"
    );
    let models = call(&driver, method::MODELS, json!({})).await;
    assert!(matches!(&models, Err(CallError::Unknown)), "{models:?}");
    let setup = json!({"mcp_url": "http://127.0.0.1:7777/mcp", "skill": "",
        "hook": "steery hook canvas", "door": "ws://127.0.0.1:7777/door", "release": "7.0.0",
        "timeout": 120});
    let plan = call(&driver, method::SETUP_PLAN, setup.clone())
        .await
        .unwrap();
    assert_eq!(
        plan["found"]["binary"],
        env!("CARGO_BIN_EXE_steery-driver-canvas")
    );
    assert!(plan["install"].is_null(), "{plan}");
    assert!(plan["needs"].is_null(), "signed in, so no need: {plan}");
    assert_eq!(
        plan["entries"],
        json!([{"path": canvas_home(&home).join("steery.json"), "format": "json", "at": "/door",
                "value": "ws://127.0.0.1:7777/door", "carries": ["plugin"]}])
    );

    let new = json!({"act": "new", "cwd": cwd, "folder": home.join("turn"), "worktree": false});
    let mut picked = new.clone();
    picked["model"] = json!("claude-opus-5-5");
    let refused = call(&driver, method::START, picked).await;
    assert!(
        matches!(&refused, Err(CallError::Refused(outcome))
            if outcome.word == Word::SelectionUnsupported),
        "{refused:?}"
    );
    // The canvas names a new session by `start`'s `session_key` (`preset`).
    let key = "019ac4a0-2000-7000-8000-000000000002";
    let mut listed = new.clone();
    listed["model"] = json!("claude-sonnet-5-5");
    listed["session_key"] = json!(key);
    let launch = call(&driver, method::START, listed).await.unwrap();
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    assert_eq!(
        argv,
        [
            env!("CARGO_BIN_EXE_steery-driver-canvas").to_owned(),
            "turn".into(),
            "--session".into(),
            key.into(),
            "--cwd".into(),
            cwd.display().to_string()
        ]
    );

    // 1. Settled utterance runs single-pass Sonnet plotter only (`<turn>/plotter`).
    let (said, ok) = run(&home, &launch, &signed, "Sketch the login flow");
    assert!(ok, "{said:?}");
    let id = said[0]["named"].as_str().unwrap().to_owned();
    assert_eq!(id, key);
    let voices: Vec<(&str, &str)> = said
        .iter()
        .filter_map(|line| {
            Some((
                line["line"]["voice"].as_str()?,
                line["line"]["text"].as_str()?,
            ))
        })
        .collect();
    assert_eq!(
        voices,
        [
            ("plotter", "box login \"Login\" in=flow"),
            ("plotter", "login -> home \"signs in\""),
            ("plotter", "reply \"Drew the login flow.\""),
        ],
        "{said:?}"
    );
    let shapes: Vec<&str> = said
        .iter()
        .map(|line| line.as_object().unwrap().keys().next().unwrap().as_str())
        .collect();
    assert_eq!(shapes, ["named", "line", "line", "line", "tokens", "ended"]);
    let tokens: Vec<&Value> = said.iter().filter_map(|line| line.get("tokens")).collect();
    assert_eq!(
        (
            &tokens[0]["voice"],
            &tokens[0]["model"],
            &tokens[0]["in"],
            &tokens[0]["cached"],
            &tokens[0]["out"]
        ),
        (
            &json!("plotter"),
            &json!("claude-sonnet-5-5"),
            &json!(900),
            &json!(600),
            &json!(30)
        )
    );
    let ended = &said.last().unwrap()["ended"];
    assert_eq!(ended["state"], "finished", "{said:?}");
    assert!(ended.get("failure").is_none(), "{ended}");

    let asked = mock.asked();
    assert_eq!(
        asked.len(),
        1,
        "settled turn makes one Sonnet call: {asked:?}"
    );
    assert_eq!(asked[0]["model"], "claude-sonnet-5-5");
    assert_eq!(
        asked[0]["messages"][0]["content"],
        "Canvas outline:\n(empty)\n\nWords (the person stopped):\ntype \"Sketch the login flow\""
    );
    assert_eq!(asked[0]["thinking"]["type"], "disabled");
    assert_eq!(asked[0]["system"][0]["cache_control"]["type"], "ephemeral");

    let path = canvas_home(&home).join(format!("sessions/{id}.jsonl"));
    let records: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let record_kinds: Vec<&str> = records
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        record_kinds,
        [
            "session",
            "turn_began",
            "words",
            "line",
            "line",
            "line",
            "tokens",
            "turn_ended"
        ]
    );
    assert_eq!(records[0]["title"], "Sketch the login flow");
    assert_eq!(records[0]["cwd"], json!(cwd));
    assert_eq!(records[2]["text"], "Sketch the login flow");
    let turn_id = records[1]["turn"].as_str().unwrap();
    assert_eq!(records[3]["message"], format!("{turn_id}/plotter"));
    // Each JSON line is its record: the same id, time and fields.
    for (line, record) in said[1..].iter().zip(&records[3..]) {
        let body = line.as_object().unwrap().values().next().unwrap();
        for (key, value) in body.as_object().unwrap() {
            assert_eq!(&record[key], value, "{key} of {line} and {record}");
        }
    }
    assert!(
        !canvas_home(&home)
            .join(format!("sessions/{id}.pid"))
            .exists()
    );

    let located = call(&driver, method::SESSIONS_LOCATE, json!({"external_id": id}))
        .await
        .unwrap();
    assert_eq!(located["session"]["title"], "Sketch the login flow");
    let read = call(&driver, method::SESSIONS_READ, json!({"external_id": id}))
        .await
        .unwrap();
    let given = read_lines(&driver, &said).await;
    let words = of_type(&read, "words");
    let spent = of_type(&read, "tokens");
    let expected: Vec<&Value> = vec![words[1], words[2], words[3], spent[0]];
    assert_eq!(given.iter().collect::<Vec<_>>(), expected, "{read}");
    assert_eq!(of_type(&read, "model")[0]["model"], "claude-sonnet-5-5");

    // 2. Partial speech runs single-pass Haiku sketcher only (`<turn>/sketcher`).
    let partial_msg = "Canvas outline:\n(empty)\n\nsay \"sketch login\" partial=true";
    let (partial_said, ok) = run(&home, &launch, &signed, partial_msg);
    assert!(ok, "{partial_said:?}");
    let partial_voices: Vec<&str> = partial_said
        .iter()
        .filter_map(|line| line["line"]["voice"].as_str())
        .collect();
    assert_eq!(partial_voices, ["sketcher", "sketcher"], "{partial_said:?}");
    let asked_after_partial = mock.asked();
    assert_eq!(asked_after_partial.len(), 2, "{asked_after_partial:?}");
    assert_eq!(asked_after_partial[1]["model"], "claude-haiku-5-5");

    // 3. Background simplification (`[simplify]`) runs single-pass simplifier (`<turn>/simplifier`).
    let simplify_msg = "[simplify] Audit and aggressively simplify this board.\n\nCanvas outline:\nbox login \"Login\"";
    let (simp_said, ok) = run(&home, &launch, &signed, simplify_msg);
    assert!(ok, "{simp_said:?}");
    let simp_voices: Vec<&str> = simp_said
        .iter()
        .filter_map(|line| line["line"]["voice"].as_str())
        .collect();
    assert!(
        !simp_voices.is_empty() && simp_voices.iter().all(|v| *v == "simplifier"),
        "{simp_said:?}"
    );
    let asked_after_simp = mock.asked();
    assert_eq!(asked_after_simp.len(), 3, "{asked_after_simp:?}");
    assert_eq!(asked_after_simp[2]["model"], "claude-sonnet-5-5");

    let mark = call(&driver, method::RECEIPT_MARK, json!({"external_id": id}))
        .await
        .unwrap();
    let find = json!({"external_id": id, "mark": mark["mark"], "delivery": "d42"});
    let before = call(&driver, method::RECEIPT_FIND, find.clone())
        .await
        .unwrap();
    assert_eq!(before["found"], false);
    let launch = call(
        &driver,
        method::START,
        json!({"act": "continue", "external_id": id, "cwd": cwd, "folder": home.join("turn"),
               "worktree": false}),
    )
    .await
    .unwrap();
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    assert!(
        argv.windows(2)
            .any(|pair| pair == ["--session", id.as_str()]),
        "{argv:?}"
    );
    let (again, ok) = run(&home, &launch, &signed, "Again.\n\nsteery-delivery:d42");
    assert!(ok, "{again:?}");
    assert_eq!(again[0]["named"], id.as_str());
    let after = call(&driver, method::RECEIPT_FIND, find).await.unwrap();
    assert_eq!(after["found"], true);
    let held = call(&driver, method::HELD, json!({"external_id": id}))
        .await
        .unwrap();
    assert!(
        held["nobody"].is_object(),
        "the turn removed its .pid: {held}"
    );

    let refused = mock.environment("bad");
    let (failed, ok) = run(&home, &launch, &refused, "Once more");
    assert!(!ok, "a failed turn exits 1: {failed:?}");
    assert_eq!(failed.len(), 2, "{failed:?}");
    let ended = &failed[1]["ended"];
    assert_eq!(ended["state"], "failed");
    assert_eq!(
        ended["failure"],
        json!({"kind": "sign_in", "service": mock.base, "model": "claude-sonnet-5-5",
               "line": format!("Your Claude gateway at {} answered HTTP 401: invalid x-api-key.",
                   mock.base)})
    );
    // `turn/read` at 26 types that end once: `signed-out`, the harness's layer, its own line.
    let read = call(
        &driver,
        method::TURN_READ,
        json!({"turn": "t2", "line": failed[1].to_string(), "stream": "stdout"}),
    )
    .await
    .unwrap();
    assert_eq!(read["ended"]["state"], "failed", "{read}");
    assert!(read["ended"].get("error").is_none(), "{read}");
    assert_eq!(read["ended"]["outcome"]["word"], "signed-out", "{read}");
    assert_eq!(read["ended"]["outcome"]["layer"], "harness", "{read}");
    assert_eq!(
        read["ended"]["outcome"]["evidence"]["line"],
        format!(
            "Your Claude gateway at {} answered HTTP 401: invalid x-api-key.",
            mock.base
        ),
        "{read}"
    );
    let read = call(&driver, method::SESSIONS_READ, json!({"external_id": id}))
        .await
        .unwrap();
    let last = of_type(&read, "turn_ended").pop().unwrap().clone();
    assert_eq!(last["failure"]["kind"], "sign_in", "{read}");

    let signed_out = start(&home, &refused).await;
    let capacity = call(&signed_out, method::CAPACITY, json!({}))
        .await
        .unwrap();
    assert_eq!(capacity["identities"][0]["signed_in"], "no", "{capacity}");
    let plan = call(&signed_out, method::SETUP_PLAN, setup).await.unwrap();
    let need = &plan["needs"][0];
    assert_eq!(
        need["line"],
        format!(
            "Your Claude gateway at {} refused the key (HTTP 401): invalid x-api-key.",
            mock.base
        )
    );
    let ways: Vec<&str> = need["ways"]
        .as_array()
        .unwrap()
        .iter()
        .map(|way| way["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ways,
        ["api-key", "gateway", "google-api-key"],
        "no Claude Code here, so no plan sign-in"
    );
}

/// The canvas on a Google key alone (`GEMINI_API_KEY`, to a stand-in for Google on loopback):
/// `models` lists the plotter's Gemini model with provider `google`, signed in; a start may
/// name it and no Claude model. A settled turn streams Gemini's chunks into the plotter's
/// lines (a thought part is none of them, and a line may span chunks) and writes the one
/// `tokens` record: the prompt's count with its cached part, the candidates and the thoughts
/// as output. The call is the one `streamGenerateContent` of the docs: the key in
/// `x-goog-api-key`, the prompt as `systemInstruction`, one user entry, `maxOutputTokens`
/// 8192, thinking `LOW`. Partial speech runs the sketcher's Gemini model. A key Google
/// refuses (400, `API key not valid`, as its docs say) ends a turn `failed`, kind `sign_in`,
/// naming its model, read back with provider `google`, and plans the need with the Google key
/// as a fourth way; the way checks a key once, keeps a good one as `GEMINI_API_KEY` and
/// refuses a bad one. A role named for Claude where no Claude sign-in is here fails with the
/// notice, never silently on Gemini.
#[tokio::test]
async fn canvas_draws_a_turn_on_gemini_with_a_google_key() {
    let home = home("gemini");
    let mock = Mock::start();
    let signed = mock.google("good");
    let driver = start(&home, &signed).await;
    let cwd = home.join("project");
    std::fs::create_dir_all(&cwd).unwrap();

    let capacity = call(&driver, method::CAPACITY, json!({})).await.unwrap();
    assert_eq!(
        capacity["models"].as_array().unwrap().len(),
        1,
        "{capacity}"
    );
    let listed = &capacity["models"][0];
    assert_eq!(listed["model"], "gemini-4-neon", "{capacity}");
    assert_eq!(listed["vendor"], "google");
    assert_eq!(listed["vendor_model"], "gemini-4-neon");
    assert_eq!(
        listed["label"],
        "gemini-4-neon (gemini-4-hydrogen sketches)"
    );
    assert_eq!(capacity["identities"][0]["vendor"], "google", "{capacity}");
    assert_eq!(capacity["identities"][0]["signed_in"], "yes", "{capacity}");

    let new = json!({"act": "new", "cwd": cwd, "folder": home.join("turn"), "worktree": false});
    let mut picked = new.clone();
    picked["model"] = json!("claude-sonnet-5-5");
    let refused = call(&driver, method::START, picked).await;
    assert!(
        matches!(&refused, Err(CallError::Refused(outcome))
            if outcome.word == Word::SelectionUnsupported),
        "{refused:?}"
    );
    let mut named = new.clone();
    named["model"] = json!("gemini-4-neon");
    let launch = call(&driver, method::START, named).await.unwrap();

    let (said, ok) = run(&home, &launch, &signed, "Sketch the login flow");
    assert!(ok, "{said:?}");
    let id = said[0]["named"].as_str().unwrap().to_owned();
    let voices: Vec<(&str, &str)> = said
        .iter()
        .filter_map(|line| {
            Some((
                line["line"]["voice"].as_str()?,
                line["line"]["text"].as_str()?,
            ))
        })
        .collect();
    assert_eq!(
        voices,
        [
            ("plotter", "box login \"Login\" in=flow"),
            ("plotter", "login -> home \"signs in\""),
            ("plotter", "reply \"Drew the login flow.\""),
        ],
        "{said:?}"
    );
    let shapes: Vec<&str> = said
        .iter()
        .map(|line| line.as_object().unwrap().keys().next().unwrap().as_str())
        .collect();
    assert_eq!(shapes, ["named", "line", "line", "line", "tokens", "ended"]);
    let tokens = said.iter().find_map(|line| line.get("tokens")).unwrap();
    assert_eq!(
        (
            &tokens["voice"],
            &tokens["model"],
            &tokens["in"],
            &tokens["cached"],
            &tokens["out"]
        ),
        (
            &json!("plotter"),
            &json!("gemini-4-neon"),
            &json!(900),
            &json!(600),
            &json!(30)
        )
    );
    assert_eq!(
        said.last().unwrap()["ended"]["state"],
        "finished",
        "{said:?}"
    );

    let asked = mock.asked();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(
        asked[0]["path"],
        "/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
    );
    assert_eq!(asked[0]["key"], "good");
    let request = &asked[0]["request"];
    assert!(
        request["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .len()
            > 100,
        "{request}"
    );
    assert_eq!(request["contents"].as_array().unwrap().len(), 1);
    assert_eq!(request["contents"][0]["role"], "user");
    assert_eq!(
        request["contents"][0]["parts"][0]["text"],
        "Canvas outline:\n(empty)\n\nWords (the person stopped):\ntype \"Sketch the login flow\""
    );
    assert_eq!(request["generationConfig"]["maxOutputTokens"], 8192);
    assert_eq!(
        request["generationConfig"]["thinkingConfig"]["thinkingLevel"],
        "LOW"
    );

    let path = canvas_home(&home).join(format!("sessions/{id}.jsonl"));
    let records: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let record_kinds: Vec<&str> = records
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        record_kinds,
        [
            "session",
            "turn_began",
            "words",
            "line",
            "line",
            "line",
            "tokens",
            "turn_ended"
        ]
    );
    let turn_id = records[1]["turn"].as_str().unwrap();
    assert_eq!(records[3]["message"], format!("{turn_id}/plotter"));
    assert_eq!(records[3]["text"], "box login \"Login\" in=flow");
    assert_eq!(
        (
            &records[6]["voice"],
            &records[6]["model"],
            &records[6]["in"],
            &records[6]["cached"],
            &records[6]["out"]
        ),
        (
            &json!("plotter"),
            &json!("gemini-4-neon"),
            &json!(900),
            &json!(600),
            &json!(30)
        )
    );
    let read = call(&driver, method::SESSIONS_READ, json!({"external_id": id}))
        .await
        .unwrap();
    assert_eq!(of_type(&read, "model")[0]["model"], "gemini-4-neon");
    assert_eq!(of_type(&read, "model")[0]["provider"], "google");
    assert_eq!(of_type(&read, "tokens")[0]["input"], 900);

    let partial = "Canvas outline:\n(empty)\n\nsay \"sketch login\" partial=true";
    let (sketched, ok) = run(&home, &launch, &signed, partial);
    assert!(ok, "{sketched:?}");
    let sketchers: Vec<&str> = sketched
        .iter()
        .filter_map(|line| line["line"]["voice"].as_str())
        .collect();
    assert_eq!(sketchers, ["sketcher", "sketcher"], "{sketched:?}");
    assert_eq!(mock.asked()[1]["model"], "gemini-4-hydrogen");

    // A role named for Claude, with no Claude sign-in here, fails: it never runs on Gemini.
    let mut claude_role = signed.clone();
    claude_role.push(("CANVAS_PLOTTER_MODEL".into(), "claude-sonnet-5-5".into()));
    let (failed, ok) = run(&home, &launch, &claude_role, "Once more");
    assert!(!ok, "{failed:?}");
    let ended = &failed.last().unwrap()["ended"];
    assert_eq!(ended["failure"]["kind"], "sign_in", "{failed:?}");
    assert_eq!(ended["failure"]["service"], "claude");
    assert_eq!(ended["failure"]["model"], "claude-sonnet-5-5");
    assert!(
        ended["failure"]["line"]
            .as_str()
            .unwrap()
            .contains("GEMINI_API_KEY"),
        "{ended}"
    );
    assert_eq!(
        mock.asked().len(),
        2,
        "no call went to Google: {:?}",
        mock.asked()
    );

    let refused = mock.google("bad");
    let (failed, ok) = run(&home, &launch, &refused, "Once more");
    assert!(!ok, "a failed turn exits 1: {failed:?}");
    assert_eq!(
        failed.last().unwrap()["ended"]["failure"],
        json!({"kind": "sign_in", "service": mock.base, "model": "gemini-4-neon",
               "line": format!("The Gemini API at {} answered HTTP 400: API key not valid. \
                                Please pass a valid API key.", mock.base)})
    );
    let failed_id = failed[0]["named"].as_str().unwrap();
    let read = call(
        &driver,
        method::SESSIONS_READ,
        json!({"external_id": failed_id}),
    )
    .await
    .unwrap();
    let last = of_type(&read, "turn_ended").pop().unwrap().clone();
    assert_eq!(last["failure"]["kind"], "sign_in", "{read}");
    assert_eq!(last["failure"]["provider"], "google", "{read}");

    let signed_out = start(&home, &refused).await;
    let capacity = call(&signed_out, method::CAPACITY, json!({}))
        .await
        .unwrap();
    assert_eq!(capacity["identities"][0]["signed_in"], "no", "{capacity}");
    assert_eq!(capacity["identities"][0]["vendor"], "google", "{capacity}");
    let setup = json!({"mcp_url": "http://127.0.0.1:7777/mcp", "skill": "",
        "hook": "steery hook canvas", "door": "ws://127.0.0.1:7777/door", "release": "7.0.0",
        "timeout": 120});
    let plan = call(&signed_out, method::SETUP_PLAN, setup).await.unwrap();
    let need = &plan["needs"][0];
    assert_eq!(
        need["line"],
        format!(
            "The Gemini API at {} refused the key (HTTP 400): API key not valid. Please pass \
                 a valid API key.",
            mock.base
        )
    );
    let ways: Vec<&str> = need["ways"]
        .as_array()
        .unwrap()
        .iter()
        .map(|way| way["id"].as_str().unwrap())
        .collect();
    assert_eq!(ways, ["api-key", "gateway", "google-api-key"]);

    let give =
        |key: &str| json!({"need": "sign-in", "way": "google-api-key", "values": {"key": key}});
    let done = call(&signed_out, method::NEEDS_GIVE, give("good"))
        .await
        .unwrap();
    assert_eq!(
        done["done"]["env"],
        json!({"GEMINI_API_KEY": "good"}),
        "{done}"
    );
    assert_eq!(
        done["done"]["line"],
        "The canvas uses your Google API key for Gemini"
    );
    let bad = call(&signed_out, method::NEEDS_GIVE, give("bad")).await;
    assert!(
        matches!(&bad, Err(CallError::Refused(outcome))
            if outcome.word == Word::Unclassified && outcome.layer == Layer::Unknown),
        "{bad:?}"
    );
    let none = call(&signed_out, method::NEEDS_GIVE, give(" ")).await;
    assert!(matches!(&none, Err(CallError::Refused { .. })), "{none:?}");
}

/// Words the runtime says through the door while a turn draws are held, answered
/// `{queued_at}`, and drawn next in the same turn; the say asked again is answered once the
/// turn took them, a say of the same throw is that say, and a chase that wants the session
/// idle is refused `harness-busy`. The settled state names the say the turn took. Every state
/// names the plotter's model, the session's, while the sketcher draws too.
#[test]
fn canvas_takes_words_said_while_it_draws() {
    use steery_sdk::wire::door::{Ask, DoorSayMode, PluginFrame, RuntimeFrame, Spoken};

    let home = home("door");
    let mock = Mock::start();
    let cwd = home.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let door = format!("ws://{}/door", listener.local_addr().unwrap());
    std::fs::write(
        canvas_home(&home).join("steery.json"),
        json!({"door": door}).to_string(),
    )
    .unwrap();
    let runtime = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut socket = tungstenite::accept(stream).unwrap();
        let mut send = |frame: RuntimeFrame| {
            let text = serde_json::to_string(&frame).unwrap();
            socket.send(tungstenite::Message::text(text)).unwrap();
        };
        // A throw's words; a chase's, which want the session idle, carry no throw.
        let say = |id: &str, words: &str, idle: bool| {
            RuntimeFrame::Ask(Ask::Say {
                id: id.into(),
                words: words.into(),
                mode: DoorSayMode::Steer,
                idle,
                throw: (!idle).then(|| "t1".into()),
            })
        };
        send(RuntimeFrame::Welcome {
            door: 1,
            entries: None,
            live: false,
            program_status: true,
            dialog: false,
        });
        send(say("s1", "Add a logout", false));
        send(say("s0", "A chase", true));
        send(say("s1", "", false));
        send(say("s2", "Add a logout", false));
        drop(send);
        let mut frames = Vec::new();
        loop {
            let text = match socket.read() {
                Ok(tungstenite::Message::Text(text)) => text,
                Ok(tungstenite::Message::Close(_)) | Err(_) => return frames,
                Ok(_) => continue,
            };
            let frame: PluginFrame = serde_json::from_str(text.as_str()).unwrap();
            if let PluginFrame::Settle { id, .. } = &frame {
                let answer = RuntimeFrame::Answer {
                    id: id.clone(),
                    ok: Spoken::default(),
                };
                let text = serde_json::to_string(&answer).unwrap();
                socket.send(tungstenite::Message::text(text)).unwrap();
            }
            frames.push(frame);
        }
    });
    let launch = json!({"argv": [env!("CARGO_BIN_EXE_steery-driver-canvas"), "turn", "--cwd", cwd],
        "cwd": cwd});
    let (said, ok) = run(&home, &launch, &mock.environment("good"), "Sketch slowly");
    assert!(ok, "{said:?}");
    assert_eq!(
        said.last().unwrap()["ended"]["state"],
        "finished",
        "{said:?}"
    );
    let frames = runtime.join().unwrap();

    let answers: Vec<(&str, Option<&Value>, Option<&str>)> = frames
        .iter()
        .filter_map(|frame| match frame {
            PluginFrame::Answer {
                id, ok, refused, ..
            } => Some((id.as_str(), ok.as_ref(), refused.as_deref())),
            _ => None,
        })
        .collect();
    let ids: Vec<&str> = answers.iter().map(|(id, ..)| *id).collect();
    assert_eq!(ids, ["s1", "s0", "s1", "s2"], "{answers:?}");
    let held = answers[0].1.unwrap();
    assert!(
        held["queued_at"].is_u64() && held.get("taken_at").is_none(),
        "{held}"
    );
    assert_eq!(answers[1].2, Some("harness-busy"));
    let taken = answers[2].1.unwrap();
    assert_eq!(taken["queued_at"], held["queued_at"]);
    assert!(
        taken["taken_at"].as_u64() >= held["queued_at"].as_u64(),
        "{taken}"
    );
    assert_eq!(answers[3].1, Some(taken), "the same throw is the same say");
    let settled = frames
        .iter()
        .rev()
        .find_map(|frame| match frame {
            PluginFrame::State { state } if !state.settled.is_empty() => Some(state),
            _ => None,
        })
        .unwrap();
    assert_eq!(settled.settled[0].says, ["s1"]);
    let models: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match frame {
            PluginFrame::State { state } => state.model.as_deref(),
            _ => None,
        })
        .collect();
    assert!(
        !models.is_empty() && models.iter().all(|model| *model == "claude-sonnet-5-5"),
        "{models:?}"
    );

    let asked = mock.asked();
    assert_eq!(
        asked.len(),
        2,
        "two settled drawings, one Sonnet call each: {asked:?}"
    );
    assert_eq!(
        asked[1]["messages"][0]["content"],
        "Canvas outline:\n(empty)\n\nWords (the person stopped):\ntype \"Add a logout\""
    );
    let id = said[0]["named"].as_str().unwrap();
    let path = canvas_home(&home).join(format!("sessions/{id}.jsonl"));
    let records: Vec<Value> = std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let words: Vec<&str> = records
        .iter()
        .filter(|record| record["kind"] == "words")
        .map(|record| record["text"].as_str().unwrap())
        .collect();
    assert_eq!(words, ["Sketch slowly", "Add a logout"]);
    let keys: Vec<&str> = records
        .iter()
        .filter_map(|record| record["message"].as_str())
        .collect();
    let turn = records[1]["turn"].as_str().unwrap();
    assert!(
        keys[..3].iter().all(|key| key.starts_with(turn)),
        "{keys:?}"
    );
    assert!(
        keys[3..].iter().all(|key| !key.starts_with(turn)),
        "a drawing's own key: {keys:?}"
    );
}

/// Run a launch as the runtime does, in an environment of `HOME`, `PATH`, `CANVAS_HOME` and
/// `claude`, its words on standard input: its JSON lines, and whether it exited 0.
fn run(
    home: &Path,
    launch: &Value,
    claude: &[(String, String)],
    words: &str,
) -> (Vec<Value>, bool) {
    let argv: Vec<String> = serde_json::from_value(launch["argv"].clone()).unwrap();
    let mut turn = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(launch["cwd"].as_str().unwrap())
        .env_clear()
        .envs(environment(home, claude))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    turn.stdin
        .take()
        .unwrap()
        .write_all(words.as_bytes())
        .unwrap();
    let output = turn.wait_with_output().unwrap();
    let lines = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (lines, output.status.success())
}

/// The events `turn/read` gives for each of a turn's lines.
async fn read_lines(driver: &Client, lines: &[Value]) -> Vec<Value> {
    let mut events = Vec::new();
    for line in lines {
        let read = call(
            driver,
            method::TURN_READ,
            json!({"turn": "t1", "line": line.to_string(), "stream": "stdout"}),
        )
        .await
        .unwrap();
        events.extend(read["events"].as_array().cloned().unwrap_or_default());
    }
    events
}

/// A gateway of the Messages API on loopback: `GET /v1/models`, and a streamed `POST
/// /v1/messages` whose text is the sketch for the sketcher's model and the refine for the
/// plotter's. A key other than `good` is refused with 401, as Anthropic's API says it.
struct Mock {
    base: String,
    asked: Arc<Mutex<Vec<Value>>>,
}

impl Mock {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&asked);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let kept = Arc::clone(&kept);
                std::thread::spawn(move || answer(stream, &kept));
            }
        });
        Self { base, asked }
    }

    fn environment(&self, token: &str) -> Vec<(String, String)> {
        vec![
            ("ANTHROPIC_BASE_URL".into(), self.base.clone()),
            ("ANTHROPIC_AUTH_TOKEN".into(), token.into()),
        ]
    }

    /// The Google key `key`, and this mock standing in for Google's address.
    fn google(&self, key: &str) -> Vec<(String, String)> {
        vec![
            ("GEMINI_API_KEY".into(), key.into()),
            ("CANVAS_GEMINI_BASE_URL".into(), self.base.clone()),
        ]
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }
}

fn answer(mut stream: TcpStream, asked: &Mutex<Vec<Value>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    reader.read_line(&mut head).unwrap();
    let (mut length, mut token) = (0, String::new());
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap(),
            "authorization" => token = value.trim().trim_start_matches("Bearer ").to_owned(),
            "x-goog-api-key" => token = value.trim().to_owned(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let google = head.contains(" /v1beta/");
    let (status, kind, text) = if google && token != "good" {
        // Google refuses an unknown key with 400, as its docs say.
        (
            "400 Bad Request",
            "application/json",
            r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#
                .to_owned(),
        )
    } else if google && head.starts_with("GET /v1beta/models ") {
        ("200 OK", "application/json", r#"{"models":[]}"#.to_owned())
    } else if google {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let path = head.split_whitespace().nth(1).unwrap().to_owned();
        let model = path
            .strip_prefix("/v1beta/models/")
            .unwrap()
            .split(':')
            .next()
            .unwrap();
        let events = match model {
            "gemini-4-hydrogen" => gemini_sse(
                &[
                    "box login \"Log",
                    "in\"\n# the login page\n\n",
                    "box home \"Home\"",
                ],
                (100, 40, 9, 3),
            ),
            _ => gemini_sse(
                &[
                    "box login \"Login\" in=flow\nlogin -> ho",
                    "me \"signs in\"\n",
                    "reply \"Drew the login flow.\"",
                ],
                (900, 600, 24, 6),
            ),
        };
        asked
            .lock()
            .unwrap()
            .push(json!({"model": model, "path": path, "key": token,
            "request": request}));
        ("200 OK", "text/event-stream", events)
    } else if token != "good" {
        (
            "401 Unauthorized",
            "application/json",
            r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#
                .to_owned(),
        )
    } else if head.starts_with("GET /v1/models ") {
        ("200 OK", "application/json", r#"{"data":[]}"#.to_owned())
    } else {
        let request: Value = serde_json::from_slice(&body).unwrap();
        let sketch = request["model"] == "claude-haiku-5-5";
        // Words said through the door while this drawing runs arrive before it ends.
        if request.to_string().contains("slowly") {
            std::thread::sleep(Duration::from_millis(400));
        }
        asked.lock().unwrap().push(request);
        let events = match sketch {
            true => sse(
                &[
                    "box login \"Log",
                    "in\"\n# the login page\n\n",
                    "box home \"Home\"",
                ],
                (100, 40, 12),
            ),
            false => sse(
                &[
                    "box login \"Login\" in=flow\nlogin -> home \"signs in\"\n",
                    "reply \"Drew the login flow.\"",
                ],
                (900, 600, 30),
            ),
        };
        ("200 OK", "text/event-stream", events)
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    );
}

/// A streamed Gemini answer in these chunks of text, with these input (cached part
/// included), cached, output (candidates) and thoughts tokens: the first chunk carries a
/// thought part too, each but the last only the prompt's count, and the last the whole usage.
fn gemini_sse(deltas: &[&str], (input, cached, output, thoughts): (u64, u64, u64, u64)) -> String {
    let last = deltas.len() - 1;
    deltas
        .iter()
        .enumerate()
        .map(|(at, text)| {
            let mut parts = vec![json!({"text": text})];
            if at == 0 {
                parts.insert(0, json!({"text": "Let me think.", "thought": true}));
            }
            let mut chunk = json!({
                "candidates": [{"content": {"role": "model", "parts": parts}, "index": 0}],
                "usageMetadata": {"promptTokenCount": input, "cachedContentTokenCount": cached},
                "modelVersion": "gemini-4-neon",
                "responseId": "r1",
            });
            if at == last {
                chunk["candidates"][0]["finishReason"] = json!("STOP");
                chunk["usageMetadata"] = json!({"promptTokenCount": input,
                    "cachedContentTokenCount": cached, "candidatesTokenCount": output,
                    "thoughtsTokenCount": thoughts, "totalTokenCount": input + output + thoughts});
            }
            format!("data: {chunk}\r\n\r\n")
        })
        .collect()
}

/// A streamed Messages answer of one text block in these deltas, with these input, cached
/// and output tokens.
fn sse(deltas: &[&str], (input, cached, output): (u64, u64, u64)) -> String {
    let mut events = vec![
        json!({"type": "message_start", "message": {"usage": {"input_tokens": input - cached,
            "cache_read_input_tokens": cached, "cache_creation_input_tokens": 0,
            "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ];
    events.extend(deltas.iter().map(|text| {
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}})
    }));
    events.extend([
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": output}}),
        json!({"type": "message_stop"}),
    ]);
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}
