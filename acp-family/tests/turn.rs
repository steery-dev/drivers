//! The turn mode of the family's drivers, run as the runtime runs it: the driver's own binary
//! at `turn`, words on its standard input, a harness's ACP server of its own (a script here,
//! which acts as the harness is measured to act) and an inbox beside it that more words are
//! told on while it runs.
//!
//! Antigravity 1.5.21 takes a second `session/prompt` while one runs, answers the first at
//! once and the second when the turn ends (measured against `agy acp` on 2026-12-01), so words
//! told on its inbox are heard at once and the runtime has no cause to stop the turn. A
//! harness that refuses a second prompt (Goose: `-32602`, "session already has active run")
//! has them wait for the run to end, and a turn that was cancelled meanwhile puts nothing
//! more into its session: on 2026-12-01 the words of an answer went in as a prompt straight
//! after the cancel, into a session that was being stopped to receive them.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

/// A harness's ACP server that acts as `FAKE_MODE` says, and keeps what it was asked in the
/// file `FAKE_LOG`, one JSON line each.
///
/// - `folds`: Antigravity's. The first prompt runs until a second comes; the second is folded
///   into the run, which answers the first prompt at once and the second after a moment.
/// - `refuses`: Goose's. A prompt runs until the turn is cancelled, which it answers
///   `cancelled`; a prompt that comes while one runs is refused. One that comes after is
///   answered.
/// - `quota`: Antigravity's at a quota (1.5.22, 2026-12-02). Every prompt is answered
///   `end_turn` at once, its only message the line the person reads after a `⚠`.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time

log = open(os.environ["FAKE_LOG"], "a")
mode = os.environ["FAKE_MODE"]
open_prompts = []
cancelled = False


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def note(what):
    log.write(json.dumps(what) + "\n")
    log.flush()


for line in sys.stdin:
    message = json.loads(line)
    method, id = message.get("method"), message.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": id, "result": {"sessionId": "sess-1"}})
    elif method == "session/prompt":
        note({"prompt": message["params"]["prompt"][0]["text"], "cancelled": cancelled})
        if mode == "quota":
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1",
                  "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
                  "text": "\n\u26a0 Individual quota reached. Resets in 3h10m24s.\n"}}}})
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
        elif mode == "folds":
            open_prompts.append(id)
            if len(open_prompts) == 2:
                send({"jsonrpc": "2.0", "id": open_prompts[0], "result": {"stopReason": "end_turn"}})
                time.sleep(0.5)
                send({"jsonrpc": "2.0", "id": open_prompts[1],
                      "result": {"stopReason": "end_turn", "usage": {"totalTokens": 1}}})
        elif open_prompts:
            send({"jsonrpc": "2.0", "id": id,
                  "error": {"code": -32602, "message": "session already has active run"}})
        elif cancelled:
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}})
        else:
            open_prompts.append(id)
    elif method == "session/cancel":
        cancelled = True
        note({"cancel": True})
        for id in open_prompts:
            send({"jsonrpc": "2.0", "id": id, "result": {"stopReason": "cancelled"}})
        open_prompts = []
"#;

/// A turn of `driver` (its binary's name) in a folder of its own.
struct Turn {
    child: Child,
    inbox: PathBuf,
    log: PathBuf,
    root: PathBuf,
}

impl Turn {
    fn start(driver: &str, mode: &str, name: &str) -> Self {
        let turn = Self::spawn(driver, mode, name, &[]);
        // Its inbox is bound once the session is named and the first words are in.
        until(|| turn.inbox.exists() && turn.asked().len() == 1);
        turn
    }

    /// The turn, its first words written; `args` go after the rest.
    fn spawn(driver: &str, mode: &str, name: &str, args: &[&str]) -> Self {
        let root = std::env::temp_dir().join(format!("steery-turn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let binary = root.join("harness");
        std::fs::write(&binary, FAKE).unwrap();
        std::fs::set_permissions(&binary, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let (inbox, log) = (root.join("inbox"), root.join("log"));
        let mut child = Command::new(bin(driver))
            .args(["turn", "--binary"])
            .arg(&binary)
            .arg("new")
            .arg("--inbox")
            .arg(&inbox)
            .args(args)
            .current_dir(&root)
            .env("HOME", &root)
            .env("FAKE_MODE", mode)
            .env("FAKE_LOG", &log)
            .env_remove("STEERY_STARTED")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"the first words")
            .unwrap();
        Self {
            child,
            inbox,
            log,
            root,
        }
    }

    /// What the harness was asked, in order.
    fn asked(&self) -> Vec<serde_json::Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The prompts the harness was asked, as their words.
    fn prompts(&self) -> Vec<String> {
        self.asked()
            .iter()
            .filter_map(|asked| asked.get("prompt")?.as_str().map(str::to_owned))
            .collect()
    }

    /// Tell the turn `words` on its inbox; the caller's stream, its words written.
    fn tell(&self, words: &str) -> UnixStream {
        let mut stream = UnixStream::connect(&self.inbox).unwrap();
        stream.write_all(words.as_bytes()).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        stream
    }

    /// Wait for the turn to end; its exit status, and what it wrote on standard output.
    fn ended(mut self) -> (std::process::ExitStatus, Vec<serde_json::Value>) {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < WAIT, "the turn did not end");
            std::thread::sleep(Duration::from_millis(50));
        };
        let mut out = String::new();
        self.child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        let lines = out
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let _ = std::fs::remove_dir_all(&self.root);
        (status, lines)
    }
}

/// The driver's binary of this crate.
fn bin(driver: &str) -> &'static Path {
    Path::new(match driver {
        "antigravity" => env!("CARGO_BIN_EXE_steery-driver-antigravity"),
        "gemini" => env!("CARGO_BIN_EXE_steery-driver-gemini"),
        other => panic!("no binary of {other}"),
    })
}

fn until(mut ready: impl FnMut() -> bool) {
    let started = Instant::now();
    while !ready() {
        assert!(started.elapsed() < WAIT, "it did not come to be");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The one line a caller of the inbox hears, within `within`.
fn heard(stream: UnixStream, within: Duration) -> String {
    stream.set_read_timeout(Some(within)).unwrap();
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .expect("the inbox said nothing in time");
    line.trim().to_owned()
}

#[test]
fn antigravity_hears_words_told_mid_turn_while_its_first_prompt_runs() {
    let turn = Turn::start("antigravity", "folds", "folds");
    // While the driven ACP turn runs, it holds a shared flock on steery/running/<id>.lock so
    // sessions/read knows the conversation and its sub-agents are live without a presence lock.
    let lock_path = turn
        .root
        .join(".gemini/antigravity-cli/steery/running/sess-1.lock");
    let probe = std::fs::File::open(&lock_path).expect("the driven turn created its liveness lock");
    assert!(
        lock_held_shared(&probe),
        "the driven turn holds its liveness lock while its prompt runs"
    );
    // The first prompt runs until another comes, so a turn that held these words until it
    // ended would never answer, and the runtime would stop it to put them in.
    let said = heard(turn.tell("and also this"), Duration::from_secs(5));
    assert_eq!(said, "heard");
    assert_eq!(
        turn.prompts(),
        ["the first words", "and also this"],
        "the words went in as a second prompt, whole"
    );
    // Told words never cancel what runs: a second prompt folds into the run (measured against
    // `agy acp` 1.5.21 with a 40 s shell loop: the loop ran to its end). The tool that
    // ended "terminated" on 2026-12-01 was cut by the `session/cancel` of a forced stop.
    assert!(
        !turn
            .asked()
            .iter()
            .any(|asked| asked.get("cancel").is_some()),
        "the turn cancelled nothing"
    );
    let (status, lines) = turn.ended();
    assert!(status.success(), "the turn ended well: {status}");
    assert!(
        !lock_held_shared(&probe),
        "the driven turn released its liveness lock once it closed"
    );
    let answers: Vec<_> = lines
        .iter()
        .filter(|line| line.get("method").is_none())
        .filter_map(|line| line.pointer("/result/stopReason"))
        .collect();
    assert_eq!(
        answers,
        ["end_turn", "end_turn"],
        "both prompts were answered"
    );
}

#[test]
fn a_cancelled_turn_puts_no_told_words_into_its_session() {
    let turn = Turn::start("gemini", "refuses", "cancelled");
    // Gemini refuses a second prompt while one runs: the words wait for its end, and their
    // caller is told once they went in, or why not.
    let caller = turn.tell("an answer that waits");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        turn.prompts(),
        ["the first words"],
        "nothing goes in beside a run"
    );
    let pid = turn.child.id().to_string();
    let signalled = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
    assert!(signalled.success());
    // The turn cancels its harness's run, which ends as cancelled: the words that waited
    // have nothing to go into.
    let said = heard(caller, Duration::from_secs(10));
    assert_eq!(said, "the turn is ending");
    until(|| {
        turn.asked()
            .iter()
            .any(|asked| asked.get("cancel").is_some())
    });
    // Given the turn a moment to do what it must not.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        turn.prompts(),
        ["the first words"],
        "no prompt was sent after the cancel"
    );
    let (_, lines) = turn.ended();
    assert!(
        lines
            .iter()
            .filter(|line| line.get("method").is_none())
            .any(|line| line.pointer("/result/stopReason") == Some(&"cancelled".into())),
        "the run ended as cancelled"
    );
}

#[test]
fn antigravity_ends_a_turn_failed_on_a_quota_it_says_only_in_words() {
    // The hook keeps the document of the turn's end beside the turn, and gives no words.
    let name = "quota";
    let ended =
        std::env::temp_dir().join(format!("steery-turn-{name}-{}.json", std::process::id()));
    let hook = format!("sh -c 'cat > {}' --", ended.display());
    let turn = Turn::spawn("antigravity", "quota", name, &["--hook", &hook]);
    let (status, lines) = turn.ended();
    assert!(status.success(), "the turn ended well: {status}");
    // Right after the harness's `end_turn`, the turn's own line says the turn failed, with
    // the harness's words: the runtime reads it as the turn's end.
    let answered = lines
        .iter()
        .position(|line| line.pointer("/result/stopReason") == Some(&"end_turn".into()))
        .expect("the harness answered the prompt");
    assert_eq!(
        lines.get(answered + 1),
        Some(&serde_json::json!({"failed": "Individual quota reached. Resets in 3h10m24s."}))
    );
    // Steery's hook hears that the turn failed, so it asks the session for no report.
    let document: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&ended).unwrap()).unwrap();
    assert_eq!(
        document["error"],
        "Individual quota reached. Resets in 3h10m24s."
    );
    let _ = std::fs::remove_file(&ended);
}

#[cfg(unix)]
fn lock_held_shared(file: &std::fs::File) -> bool {
    use std::os::fd::AsRawFd as _;
    let fd = file.as_raw_fd();
    unsafe {
        if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
            libc::flock(fd, libc::LOCK_UN);
            false
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK)
        }
    }
}
