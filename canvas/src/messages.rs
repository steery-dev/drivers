//! A gateway's or a key's side of Claude access (API.md §6.0, §6.1): the check, `GET
//! <base>/v1/models`, and one streamed `POST <base>/v1/messages` per message: `stream: true`,
//! `anthropic-version: 2023-06-01`, the prompt as one system block cached `ephemeral`,
//! thinking off, `max_tokens` 8,192.
//!
//! The call blocks on its own thread and hands each server-sent event to the drawer. One
//! that sends no event within [`FIRST_BYTE`] fails; an abort drops the drawer's side, and
//! the thread ends at its next event or with the process. That relay ([`relay`], [`forward`])
//! is the one Gemini's call uses too ([`crate::gemini`]).

use std::io::BufRead as _;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::access::{CHECK, Direct, FIRST_BYTE, Failure, Reading, Usage, api_words, kind_of};

const VERSION: &str = "2023-06-01";
const MAX_TOKENS: u32 = 8192;

pub fn agent(within: Option<std::time::Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(within)
        .build()
        .into()
}

/// The check: none where the key is taken, else the notice.
pub fn check(direct: &Direct) -> Option<String> {
    let request = agent(Some(CHECK))
        .get(format!("{}/v1/models", direct.base))
        .header("anthropic-version", VERSION);
    let mut response = match direct.authorize(request).call() {
        Ok(response) => response,
        Err(e) => {
            return Some(format!(
                "{} did not answer within {} s: {e}",
                direct.place(),
                CHECK.as_secs()
            ));
        }
    };
    let status = response.status();
    if status.is_success() {
        return None;
    }
    let body = response.body_mut().read_to_string().unwrap_or_default();
    let words = api_words(&body, status.canonical_reason());
    Some(match status.as_u16() {
        401 | 403 => format!(
            "{} refused the key (HTTP {}): {words}",
            direct.place(),
            status.as_u16()
        ),
        code => format!(
            "{} failed the sign-in check (HTTP {code}): {words}",
            direct.place()
        ),
    })
}

/// One message to `model` under `system`: its text to `text` as it streams, and its tokens.
pub async fn stream(
    direct: &Direct,
    model: &str,
    system: &str,
    message: &str,
    text: &mut dyn FnMut(&str),
) -> Result<Option<Usage>, Failure> {
    let body = json!({
        "model": model,
        "max_tokens": MAX_TOKENS,
        "stream": true,
        "system": [{"type": "text", "text": system, "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": message}],
        "thinking": {"type": "disabled"},
    })
    .to_string();
    let call = direct.clone();
    let mut reading = Reading::new(&direct.base);
    relay(
        &direct.base,
        &direct.place(),
        move |events| post(&call, &body, &events),
        |event| reading.event(event, text),
    )
    .await?;
    Ok(reading.spent)
}

/// A streamed call: `call` runs on a thread of its own and sends each event, or the failure,
/// to its channel; `each` reads each event in order. A call that sends nothing within
/// [`FIRST_BYTE`] fails in the words of `place`, naming `service`.
pub async fn relay(
    service: &str,
    place: &str,
    call: impl FnOnce(mpsc::UnboundedSender<Result<Value, Failure>>) + Send + 'static,
    mut each: impl FnMut(&Value) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let (events, mut said) = mpsc::unbounded_channel();
    std::thread::spawn(move || call(events));
    let mut next = tokio::time::timeout(FIRST_BYTE, said.recv())
        .await
        .map_err(|_| {
            Failure::other(
                service,
                format!("{place} sent nothing in {} s.", FIRST_BYTE.as_secs()),
            )
        })?;
    loop {
        match next {
            None => return Ok(()),
            Some(Err(failure)) => return Err(failure),
            Some(Ok(event)) => each(&event)?,
        }
        next = said.recv().await;
    }
}

/// The call itself: each `data:` event to `events`, or the failure.
fn post(direct: &Direct, body: &str, events: &mpsc::UnboundedSender<Result<Value, Failure>>) {
    let request = agent(None)
        .post(format!("{}/v1/messages", direct.base))
        .header("anthropic-version", VERSION)
        .header("content-type", "application/json");
    let response = match direct.authorize(request).send(body) {
        Ok(response) => response,
        Err(e) => {
            let line = format!("{} did not answer: {e}", direct.place());
            let _ = events.send(Err(Failure::other(&direct.base, line)));
            return;
        }
    };
    let status = response.status();
    let mut answer = response.into_body();
    if !status.is_success() {
        let words = api_words(
            &answer.read_to_string().unwrap_or_default(),
            status.canonical_reason(),
        );
        let _ = events.send(Err(Failure {
            kind: kind_of(Some(status.as_u16()), &words),
            service: direct.base.clone(),
            line: format!(
                "{} answered HTTP {}: {words}",
                direct.place(),
                status.as_u16()
            ),
        }));
        return;
    }
    forward(answer.into_reader(), &direct.base, &direct.place(), events);
}

/// Each `data:` event of the server-sent stream `answer` to `events`, until the stream ends,
/// its reader is gone, or the stream is cut (a failure, in the words of `place`).
pub fn forward(
    answer: impl std::io::Read,
    service: &str,
    place: &str,
    events: &mpsc::UnboundedSender<Result<Value, Failure>>,
) {
    for line in std::io::BufReader::new(answer).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                let line = format!("{place} cut its stream: {e}");
                let _ = events.send(Err(Failure::other(service, line)));
                return;
            }
        };
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
            continue;
        };
        if events.send(Ok(event)).is_err() {
            return;
        }
    }
}
