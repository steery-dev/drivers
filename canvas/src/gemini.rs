//! A Google key's side of Gemini access (API.md §6.0, §6.1): the check, `GET
//! <base>/v1beta/models`, and one streamed `POST
//! <base>/v1beta/models/<model>:streamGenerateContent?alt=sse` per message, the key in
//! `x-goog-api-key`: the prompt as `systemInstruction`, the message as the one user entry of
//! `contents`, `maxOutputTokens` 8,192 and the lowest thinking level the Gemini 4 models take,
//! `LOW` (Claude runs with thinking off; Gemini 4 cannot turn it off).
//!
//! It is [`crate::messages`]'s call in Gemini's words: the call blocks on its own thread and
//! hands each server-sent chunk to the drawer, through the same relay, and the drawer reads
//! the chunks into the same text and tokens ([`crate::access::Reading::chunk`]).
//!
//! Google's docs (<https://aistudio.google.com/docs/thinking.md?generate-content=true>,
//! <https://ai.google.dev/api/generate-content>, <https://aistudio.google.com/docs/api-errors.md?generate-content=true>)
//! say that a key Gemini does not know answers `400` `INVALID_ARGUMENT` (`API key not valid`),
//! a key without the right to the model `403` `PERMISSION_DENIED`, and a limit or an empty
//! prepaid balance `429` or `402` `RESOURCE_EXHAUSTED`.

use serde_json::{Value, json};
use steery_sdk::wire::harness::FailureKind;
use tokio::sync::mpsc;

use crate::access::{CHECK, Failure, Google, Reading, Usage, api_words, kind_of};
use crate::messages::{agent, forward, relay};

const MAX_TOKENS: u32 = 8192;
/// The lowest level that both Gemini 4 Neon and Gemini 4 Hydrogen take.
const THINKING: &str = "LOW";

/// What Gemini made of a key.
pub enum Checked {
    /// It answered the list of models.
    Taken,
    /// It refused the key, in these words.
    Refused(String),
    /// It said nothing of the key: it did not answer, or answered with another failure.
    Unchecked(String),
}

/// The check: one `GET <base>/v1beta/models` with the key, which costs no tokens.
pub fn check(google: &Google) -> Checked {
    let request = agent(Some(CHECK)).get(format!("{}/v1beta/models", google.base));
    let mut response = match google.authorize(request).call() {
        Ok(response) => response,
        Err(e) => {
            return Checked::Unchecked(format!(
                "{} did not answer within {} s: {e}",
                google.place(),
                CHECK.as_secs()
            ));
        }
    };
    let status = response.status();
    if status.is_success() {
        return Checked::Taken;
    }
    let body = response.body_mut().read_to_string().unwrap_or_default();
    let words = api_words(&body, status.canonical_reason());
    let code = status.as_u16();
    match kind(Some(code), status_of(&body).as_deref(), &words) {
        FailureKind::SignIn => Checked::Refused(format!(
            "{} refused the key (HTTP {code}): {words}",
            google.place()
        )),
        _ => Checked::Unchecked(format!(
            "{} failed the sign-in check (HTTP {code}): {words}",
            google.place()
        )),
    }
}

/// The kind of a failure from its HTTP status (or the `error.code` of a stream), the
/// `error.status` Google names and its words. Google refuses an unknown key with `400`, which
/// no other API's words would say, so those words say it too.
pub fn kind(code: Option<u16>, status: Option<&str>, words: &str) -> FailureKind {
    if matches!(status, Some("UNAUTHENTICATED" | "PERMISSION_DENIED"))
        || words.to_lowercase().contains("api key not valid")
    {
        return FailureKind::SignIn;
    }
    if status == Some("RESOURCE_EXHAUSTED") {
        return FailureKind::RateLimit;
    }
    kind_of(code, words)
}

/// The `error.status` of an error answer's body.
fn status_of(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body.trim())
        .ok()?
        .get("error")?
        .get("status")?
        .as_str()
        .map(str::to_owned)
}

/// One message to `model` under `system`: its text to `text` and its thinking summaries to
/// `thought` as they stream, and its tokens.
pub async fn stream(
    google: &Google,
    model: &str,
    system: &str,
    message: &str,
    text: &mut dyn FnMut(&str),
    thought: &mut dyn FnMut(&str),
) -> Result<Option<Usage>, Failure> {
    let body = json!({
        "systemInstruction": {"parts": [{"text": system}]},
        "contents": [{"role": "user", "parts": [{"text": message}]}],
        "generationConfig": {
            "maxOutputTokens": MAX_TOKENS,
            "thinkingConfig": {"thinkingLevel": THINKING},
        },
    })
    .to_string();
    let url = format!(
        "{}/v1beta/models/{model}:streamGenerateContent?alt=sse",
        google.base
    );
    let call = google.clone();
    let mut reading = Reading::new(&google.base);
    relay(
        &google.base,
        &google.place(),
        move |events| post(&call, &url, &body, &events),
        |chunk| reading.chunk(chunk, text, thought),
    )
    .await?;
    Ok(reading.spent)
}

/// The call itself: each `data:` chunk to `events`, or the failure.
fn post(google: &Google, url: &str, body: &str, events: &mpsc::UnboundedSender<Result<Value, Failure>>) {
    let request = agent(None)
        .post(url)
        .header("content-type", "application/json");
    let response = match google.authorize(request).send(body) {
        Ok(response) => response,
        Err(e) => {
            let line = format!("{} did not answer: {e}", google.place());
            let _ = events.send(Err(Failure::other(&google.base, line)));
            return;
        }
    };
    let status = response.status();
    let mut answer = response.into_body();
    if !status.is_success() {
        let body = answer.read_to_string().unwrap_or_default();
        let words = api_words(&body, status.canonical_reason());
        let _ = events.send(Err(Failure {
            kind: kind(Some(status.as_u16()), status_of(&body).as_deref(), &words),
            service: google.base.clone(),
            line: format!(
                "{} answered HTTP {}: {words}",
                google.place(),
                status.as_u16()
            ),
        }));
        return;
    }
    forward(answer.into_reader(), &google.base, &google.place(), events);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(chunks: &[Value]) -> (String, String, Option<Usage>) {
        let mut reading = Reading::new("gemini");
        let mut said = String::new();
        let mut thought = String::new();
        for chunk in chunks {
            reading
                .chunk(chunk, &mut |text| said.push_str(text), &mut |t| {
                    thought.push_str(t)
                })
                .unwrap();
        }
        (said, thought, reading.spent)
    }

    /// Text parts join as they stream, thoughts stream separately to `thought`, and the usage
    /// is the last chunk's: the prompt's count holds the cached part, and the thoughts count as
    /// output.
    #[test]
    fn a_stream_reads_as_text_and_tokens() {
        let (said, thought, spent) = read(&[
            json!({"candidates": [{"content": {"role": "model", "parts": [
                {"text": "thinking", "thought": true}, {"text": "box a"}]}}],
                "usageMetadata": {"promptTokenCount": 10}}),
            json!({"candidates": [{"content": {"parts": [{"text": " \"A\""}]},
                "finishReason": "STOP"}],
                "usageMetadata": {"promptTokenCount": 900, "cachedContentTokenCount": 600,
                    "candidatesTokenCount": 30, "thoughtsTokenCount": 12,
                    "totalTokenCount": 942}}),
        ]);
        assert_eq!(said, "box a \"A\"");
        assert_eq!(thought, "thinking");
        let spent = spent.unwrap();
        assert_eq!((spent.input, spent.cached, spent.output), (900, 600, 42));
    }

    #[test]
    fn a_blocked_prompt_and_an_error_chunk_fail() {
        let mut reading = Reading::new("gemini");
        let blocked = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        let failure = reading.chunk(&blocked, &mut |_| {}, &mut |_| {}).unwrap_err();
        assert_eq!(failure.kind, FailureKind::Other);
        assert!(failure.line.contains("SAFETY"), "{}", failure.line);
        let error = json!({"error": {"code": 429, "message": "Quota.", "status": "RESOURCE_EXHAUSTED"}});
        let failure = reading.chunk(&error, &mut |_| {}, &mut |_| {}).unwrap_err();
        assert_eq!((failure.kind, failure.line.as_str()), (FailureKind::RateLimit, "Quota."));
    }

    #[test]
    fn google_words_pick_the_kind() {
        let key = "API key not valid. Please pass a valid API key.";
        assert_eq!(kind(Some(400), Some("INVALID_ARGUMENT"), key), FailureKind::SignIn);
        assert_eq!(kind(Some(403), Some("PERMISSION_DENIED"), "no"), FailureKind::SignIn);
        assert_eq!(kind(Some(429), Some("RESOURCE_EXHAUSTED"), "slow"), FailureKind::RateLimit);
        assert_eq!(kind(Some(402), Some("RESOURCE_EXHAUSTED"), "credit"), FailureKind::RateLimit);
        assert_eq!(kind(Some(400), Some("INVALID_ARGUMENT"), "typo"), FailureKind::Other);
        assert_eq!(kind(Some(503), Some("UNAVAILABLE"), "busy"), FailureKind::Other);
    }
}
