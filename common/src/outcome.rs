//! Protocol 24's typed outcomes (`steery_sdk::refusal::Outcome`), made once from what a
//! driver already classifies. A driver's turn follower still names a failure with the words
//! of 23 (`refused`, `ended.error`); [`turn_line`] says that line in the shape of the
//! protocol picked, so the classification lives in one place per driver and its shape here.
//! Where a driver has no word of its own for a harness's failure line, [`read`] reads one
//! from the line's words, the one classifier every driver shares.

use steery_sdk::Error;
use steery_sdk::refusal::{self, BusyHolder, Evidence, Outcome, Word};
use steery_sdk::wire::harness::{Ended, Event, Failure, FailureKind, Stage, TurnLine, TurnState};

/// An end of a turn as a driver's follower says it, in protocol 23's words: its state and the
/// harness's own line. [`turn_line`] says it as the protocol picked.
pub fn ended(state: TurnState, error: Option<String>) -> Ended {
    Ended {
        state,
        error,
        outcome: None,
        account: None,
        vendor_model: None,
    }
}

/// A refusal that the driver does not classify: layer `unknown`, the harness's own `line`.
pub fn unclassified(line: impl Into<String>) -> Error {
    Error::refused(Word::Unclassified, line)
}

/// A refusal for a harness's own failure `line`, of the word that its words say ([`read`]),
/// else `unclassified`.
pub fn failed(line: impl Into<String>) -> Error {
    let line: String = line.into();
    Error::outcome(of(Word::Unclassified, &line, None, &Spent::default()))
}

/// What a failed turn ran on, as its driver knows it: the vendor that serves the model, the
/// vendor's own id of the model, and the one bucket that the driver's last `capacity` says
/// the model spends. The server holds an account's allowance only where its vendor is named;
/// else it holds only that model on that machine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Spent {
    pub vendor: Option<String>,
    pub vendor_model: Option<String>,
    pub bucket: Option<String>,
}

/// A refusal for a conversation that someone holds, and who, where the driver can tell.
pub fn busy(holder: BusyHolder, line: impl Into<String>) -> Error {
    let mut outcome = Outcome::new(Word::Busy, line);
    outcome.evidence.holder = Some(holder);
    Error::outcome(outcome)
}

/// The word of protocol 24 that a word a driver's classifier said, `said`, means. A driver
/// says `gone` itself, and only where the harness's own store has no such conversation; a
/// `not-found` that no lookup made is no `gone`. So `not-found`, `refused` and `no-session`
/// (the harness named no conversation, which 24 has no word for) are `unclassified`, and
/// `harness-busy` and `held` are `busy`. Any other word that 24 does not have is kept
/// verbatim, as an unknown word at layer `unknown`: it is never folded into another word.
pub fn word(said: &str) -> Word {
    match said {
        refusal::HARNESS_BUSY | refusal::HELD => Word::Busy,
        refusal::NOT_FOUND | refusal::REFUSED | refusal::NO_SESSION => Word::Unclassified,
        other => Word::read(other, steery_sdk::OUTCOMES),
    }
}

/// The word that a failure the harness recorded is: `limited` for a limit of the account,
/// `unavailable` for a service that refuses every client (a 5xx), `signed-out`,
/// `context-full`, else `unclassified`.
fn kind_word(failure: &Failure) -> Word {
    match failure.kind {
        FailureKind::RateLimit => Word::Limited,
        FailureKind::SignIn => Word::SignedOut,
        FailureKind::ContextFull => Word::ContextFull,
        FailureKind::Other => Word::Unclassified,
    }
}

/// The outcome of `word` on `line`, with what `failure` typed: its status, code, retry time
/// and model. A driver's own word wins; where it has none (`unclassified`), the line's words
/// say one ([`read`]). A status or retry time that `failure` does not type is read from the
/// line. A `limited` that a 5xx answered is the provider's, `unavailable`. A `limited` or
/// `unavailable` names what `spent` says: its vendor and model, and a `limited` its bucket.
/// An `offline` says only its cause, which the server shows verbatim. A `busy` the driver
/// read in a line names no holder it can tell: `unknown`.
pub fn of(word: Word, line: &str, failure: Option<&Failure>, spent: &Spent) -> Outcome {
    let line = failure
        .map(|failure| failure.line.as_str())
        .filter(|said| !said.trim().is_empty())
        .unwrap_or(line);
    let code = failure.and_then(|failure| failure.code.as_deref());
    let status = failure
        .and_then(|failure| failure.http_status)
        .or_else(|| http_status(line));
    let word = match word {
        Word::Unclassified => read(line, code, status),
        word => word,
    };
    let word = match (word, status) {
        (Word::Limited, Some(500..=599)) => Word::Unavailable,
        (word, _) => word,
    };
    let retry_at = failure.and_then(|failure| failure.retry_at).or_else(|| {
        matches!(word, Word::Limited | Word::Unavailable)
            .then(|| retry_after(line))
            .flatten()
            .and_then(|after| crate::quota::now().checked_add(after))
    });
    let said = match word {
        Word::Offline => unreachable(line).unwrap_or(line),
        _ => line,
    };
    let mut outcome = Outcome::new(word, said);
    let spends = matches!(outcome.word, Word::Limited | Word::Unavailable);
    outcome.evidence = Evidence {
        status,
        vendor_code: code.map(str::to_owned),
        retry_at,
        vendor: spent.vendor.clone().filter(|_| spends),
        bucket: spent
            .bucket
            .clone()
            .filter(|_| outcome.word == Word::Limited),
        vendor_model: spent
            .vendor_model
            .clone()
            .filter(|_| spends)
            .or_else(|| failure.and_then(|failure| failure.model.clone())),
        ..outcome.evidence
    };
    if outcome.word == Word::Busy {
        outcome.evidence.holder = Some(BusyHolder::Unknown);
    }
    outcome
}

/// Words of a line that say its harness is not signed in to its account.
const SIGNED_OUT: &[&str] = &[
    "not logged in",
    "run /login",
    "please log in",
    "please login",
    "re-login",
    "relogin",
    "login required",
    "sign in again",
    "sign-in required",
    "auth_unavailable",
    "auth_failed",
    "auth-failed",
    "authentication_failed",
    "authentication_error",
    "authentication required",
    "not authenticated",
    "unauthenticated",
    "no api key",
    "missing api key",
    "invalid api key",
    "invalid_api_key",
    "invalid x-api-key",
    "token expired",
    "token has expired",
    "session expired",
    "credentials expired",
    "expired credentials",
    "refresh token",
    "unauthorized",
];

/// Words of a line that say the conversation is over its model's context.
const CONTEXT_FULL: &[&str] = &[
    "context_size_exceeded",
    "context_length_exceeded",
    "context_window_exceeded",
    "contextwindowexceeded",
    "contextoverflow",
    "context_overflow",
    "prompt is too long",
    "input is too long",
    "request is too large",
    "exceeds the context window",
    "exceeds the maximum context",
    "maximum context length",
    "token limit exceeded",
    "too many tokens",
];

/// A vendor's codes for a model that refused the request.
const REFUSAL_CODES: &[&str] = &[
    "refusal",
    "content_filter",
    "content_policy",
    "content_policy_violation",
    "safety",
    "safety_filter",
    "policy_violation",
];

/// Words of a line that say the model refused the request.
const REFUSED_REQUEST: &[&str] = &[
    "content_filter",
    "content_policy_violation",
    "safety_filter",
    "blocked by safety",
    "content moderation",
    "model refused",
    "policy refusal",
    "stop_reason: refusal",
    "stop_reason\":\"refusal",
    "finish_reason: refusal",
    "finish_reason\":\"refusal",
];

/// Words of a line that say the account's allowance is used up.
const LIMITED: &[&str] = &[
    "resource_exhausted",
    "resourceexhausted",
    "rate_limit",
    "rate limit",
    "rate-limit",
    "ratelimit",
    "usage_limit",
    "usage limit",
    "usagelimitexceeded",
    "too many requests",
    "quota reached",
    "quota exceeded",
    "quota_exceeded",
    "insufficient_quota",
    "out of quota",
];

/// Words of a line that say the provider is down or overloaded.
const UNAVAILABLE: &[&str] = &[
    "overloaded",
    "capacity exhausted",
    "bad gateway",
    "gateway timeout",
    "service unavailable",
    "temporarily unavailable",
    "internal server error",
];

/// Why a harness could not reach its model service, in the short words the server shows,
/// by the words of its line: a code of the system (`ECONNREFUSED`) or the words a harness
/// writes beside it. The first cause whose words the line holds is the one.
const UNREACHABLE: &[(&str, &[&str])] = &[
    ("connection refused", &["econnrefused", "connection refused"]),
    (
        "connection reset",
        &[
            "econnreset",
            "connection reset",
            "socket hang up",
            "socket closed",
            "connection closed",
            "connection dropped",
            "broken pipe",
            "epipe",
            "unexpected eof",
            "premature close",
            "stream closed",
            "stream error",
        ],
    ),
    (
        "name did not resolve",
        &["enotfound", "eai_again", "getaddrinfo", "could not resolve host"],
    ),
    (
        "connection timed out",
        &["etimedout", "connection timed out", "connect timeout", "request timed out"],
    ),
    (
        "network unreachable",
        &["ehostunreach", "enetunreach", "network is unreachable", "no route to host"],
    ),
    (
        PROXY,
        &["proxy may be blocking", "proxyerror", "proxy error", "proxy connection"],
    ),
    ("connection failed", &["connection error", "network error", "fetch failed"]),
];

/// The cause of a proxy that refused the connection. The status of its refusal is the
/// proxy's, never the model service's, so it is `offline` whatever status it names.
const PROXY: &str = "proxy refused the connection";

/// The word that a harness's failure `line` says by its words, with the vendor's `code` and
/// the HTTP `status` where known, strongest first: `signed-out` (or a 401), `context-full`,
/// `refused-request`, a 429 `limited` and a 5xx `unavailable`, `limited`, `unavailable`, and
/// `offline` where no status says the service answered or a proxy refused. Else
/// `unclassified`.
pub fn read(line: &str, code: Option<&str>, status: Option<u16>) -> Word {
    let line = line.to_ascii_lowercase();
    let code = code.map(str::to_ascii_lowercase);
    let has = |words: &[&str]| {
        words.iter().any(|word| {
            line.contains(word) || code.as_deref().is_some_and(|code| code.contains(word))
        })
    };
    let refusal = code
        .as_deref()
        .is_some_and(|code| REFUSAL_CODES.contains(&code))
        || line.trim_start().strip_prefix("refusal").is_some_and(|rest| {
            !rest
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        || has(REFUSED_REQUEST);
    if status == Some(401) || has(SIGNED_OUT) {
        Word::SignedOut
    } else if has(CONTEXT_FULL) {
        Word::ContextFull
    } else if refusal {
        Word::RefusedRequest
    } else if status == Some(429) {
        Word::Limited
    } else if matches!(status, Some(500..=599)) {
        Word::Unavailable
    } else if has(LIMITED) {
        Word::Limited
    } else if has(UNAVAILABLE) {
        Word::Unavailable
    } else if unreachable(&line).is_some_and(|cause| status.is_none() || cause == PROXY) {
        Word::Offline
    } else {
        Word::Unclassified
    }
}

/// Why the harness of `line` could not reach its model service ([`UNREACHABLE`]).
fn unreachable(line: &str) -> Option<&'static str> {
    let line = line.to_ascii_lowercase();
    UNREACHABLE
        .iter()
        .find(|(_, words)| words.iter().any(|word| line.contains(word)))
        .map(|(cause, _)| *cause)
}

/// The 4xx or 5xx HTTP status that `line` names: leading (`429 …`, `RESOURCE_EXHAUSTED 429
/// …`) or after `http`, `status`, `error` or `code` (`HTTP 429`, `HTTP/1.1 503`,
/// `status=429`, `status_code: 401`, `error (503)`).
fn http_status(line: &str) -> Option<u16> {
    let trimmed = line.trim_start();
    if let Some(status) = three_digits(trimmed) {
        return Some(status);
    }
    let mut words = trimmed.split_whitespace();
    if let (Some(first), Some(second)) = (words.next(), words.next()) {
        let first = first.trim_end_matches(':');
        if first
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && first.bytes().any(|b| b.is_ascii_uppercase())
            && let Some(status) = three_digits(second)
        {
            return Some(status);
        }
    }
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let separators = |extra: &'static [char]| {
        move |c: char| matches!(c, ' ' | '\t' | ':' | '=') || extra.contains(&c)
    };
    (0..lower.len())
        .filter(|&at| lower.is_char_boundary(at))
        .filter(|&at| at == 0 || !(bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_'))
        .find_map(|at| {
            let rest = &lower[at..];
            let after = if let Some(after) = rest.strip_prefix("http") {
                let after = after.strip_prefix('/').map_or(after, |version| {
                    version.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.')
                });
                after
                    .strip_prefix(separators(&['-']))
                    .map(|after| after.trim_start_matches(separators(&[])))
            } else if let Some(after) = rest.strip_prefix("status") {
                let after = ["_code", "-code", " code"]
                    .iter()
                    .find_map(|code| after.strip_prefix(code))
                    .unwrap_or(after);
                after
                    .strip_prefix(separators(&[]))
                    .map(|after| after.trim_start_matches(separators(&[])))
            } else {
                rest.strip_prefix("error")
                    .or_else(|| rest.strip_prefix("code"))
                    .and_then(|after| after.strip_prefix(separators(&['('])))
                    .map(|after| after.trim_start_matches(separators(&['('])))
            };
            after.and_then(three_digits)
        })
}

/// The status that `token` starts with: three digits from 400 to 599 that no letter, digit
/// or `_` follows.
fn three_digits(token: &str) -> Option<u16> {
    let bytes = token.as_bytes();
    if bytes.len() < 3
        || !matches!(bytes[0], b'4' | b'5')
        || !bytes[1].is_ascii_digit()
        || !bytes[2].is_ascii_digit()
        || bytes
            .get(3)
            .is_some_and(|next| next.is_ascii_alphanumeric() || *next == b'_')
    {
        return None;
    }
    token[..3].parse().ok()
}

/// How long, in milliseconds, `line` says to wait before the service takes requests again:
/// `retry-after-ms=<ms>`, `Provider requested <duration>`, `Resets in <duration>`, `retry
/// in`, `try again in`, `retry after`, or `retry-after:`/`retry-after=` with seconds or a
/// duration. A wait over a year is none.
fn retry_after(line: &str) -> Option<u64> {
    let lower = line.to_ascii_lowercase();
    if let Some((_, rest)) = lower.rsplit_once("retry-after-ms=") {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(ms) = digits.parse::<u64>()
            && (1..=YEAR).contains(&ms)
        {
            return Some(ms);
        }
    }
    if let Some((_, rest)) = lower.rsplit_once("provider requested ")
        && let Some(ms) = span(rest, false)
    {
        return Some(ms);
    }
    [
        ("resets in ", false),
        ("retry in ", false),
        ("try again in ", false),
        ("retry after ", false),
        ("retry-after:", true),
        ("retry-after=", true),
    ]
    .iter()
    .find_map(|(marker, bare)| {
        let at = lower.rfind(marker)?;
        span(&lower[at + marker.len()..], *bare)
    })
}

/// A year, in milliseconds.
const YEAR: u64 = 365 * 86_400_000;

/// The duration that `text`, lower case, starts with, in milliseconds: numbers each with a
/// unit (`97h29m`, `1 hour, 5 minutes`, `1.5s`, `250ms`); where `bare`, one number with no
/// unit is seconds.
fn span(text: &str, bare: bool) -> Option<u64> {
    let mut rest = text.trim_start();
    let mut total: u64 = 0;
    let mut read = false;
    loop {
        let whole_len = rest.bytes().take_while(u8::is_ascii_digit).count();
        if whole_len == 0 {
            break;
        }
        let whole: u64 = rest[..whole_len].parse().ok()?;
        let mut at = whole_len;
        let mut fraction = "";
        if rest[at..].starts_with('.') {
            let len = rest[at + 1..].bytes().take_while(u8::is_ascii_digit).count();
            if len > 0 {
                fraction = &rest[at + 1..at + 1 + len];
                at += 1 + len;
            }
        }
        let after = rest[at..].trim_start();
        let unit_len = after.bytes().take_while(u8::is_ascii_alphabetic).count();
        let scale: u64 = match &after[..unit_len] {
            "ms" => 1,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
            "d" | "day" | "days" => 86_400_000,
            "" if bare && !read => 1_000,
            _ => break,
        };
        let mut part = whole.checked_mul(scale)?;
        if !fraction.is_empty() {
            let digits = fraction.len().min(6) as u32;
            let fraction: u64 = fraction[..digits as usize].parse().ok()?;
            part = part.checked_add(fraction.checked_mul(scale)? / 10u64.pow(digits))?;
        }
        total = total.checked_add(part)?;
        read = true;
        rest = after[unit_len..].trim_start();
        rest = rest.strip_prefix(',').map_or(rest, str::trim_start);
        rest = rest.strip_prefix("and ").unwrap_or(rest);
        if unit_len == 0 {
            break;
        }
    }
    (read && (1..=YEAR).contains(&total)).then_some(total)
}

/// `turn` as the protocol `picked` says it, the line `raw` read. Before 24, a word of 24 that
/// a classifier said (`gone`) is said as the word of 23 that stands for it (`not-found`),
/// `ended` names no model (`vendor_model` is 24's), and the rest is as the driver made it.
/// From 24, its `refused` becomes `outcome`, `ended.error`
/// becomes `ended.outcome` (the driver's word for the line or the harness's recorded failure,
/// the more specific first, else the word the line's words say, [`read`]), and a line that
/// names the conversation or shows the words taken says that `stage`. An end with no line and
/// no recorded failure says no outcome: the driver does not know one. `failure` is the one the
/// driver read in the line itself, where its events do not carry it. `spent` says what the
/// turn ran on, from the failure where the driver read one; the vendor's model id that `ended`
/// names stands where it says none.
pub fn turn_line(
    picked: u32,
    raw: &str,
    mut turn: TurnLine,
    failure: Option<Failure>,
    spent: impl FnOnce(Option<&Failure>) -> Spent,
) -> TurnLine {
    if picked < steery_sdk::OUTCOMES {
        if let Some(said) = turn.refused.as_mut()
            && !refusal::ONLY_23.contains(&said.as_str())
            && let word @ Word::Gone = Word::read(said, steery_sdk::OUTCOMES)
        {
            *said = word.said_in_23(None).to_owned();
        }
        if let Some(ended) = turn.ended.as_mut() {
            ended.vendor_model = None;
        }
        return turn;
    }
    let failure = failure.or_else(|| {
        turn.events.iter().rev().find_map(|event| match event {
            Event::TurnEnded {
                failure: Some(failure),
                ..
            } => Some(failure.clone()),
            _ => None,
        })
    });
    let mut spent = spent(failure.as_ref());
    if spent.vendor_model.is_none() {
        spent.vendor_model = turn.ended.as_ref().and_then(|ended| ended.vendor_model.clone());
    }
    let recorded = failure.as_ref().map(kind_word);
    let said = turn.refused.take().map(|said| match word(&said) {
        Word::Unclassified => recorded.clone().unwrap_or(Word::Unclassified),
        word => word,
    });
    let error = turn.ended.as_mut().and_then(|ended| ended.error.take());
    let line = error.as_deref().unwrap_or(raw);
    if let Some(word) = &said {
        turn.outcome = Some(of(word.clone(), line, failure.as_ref(), &spent));
    }
    if let Some(ended) = turn.ended.as_mut()
        && ended.state != TurnState::Finished
    {
        let classified = said.or(recorded);
        ended.outcome = match (classified, &error) {
            (Some(word), _) => Some(of(word, line, failure.as_ref(), &spent)),
            (None, Some(error)) => Some(of(Word::Unclassified, error, None, &spent)),
            (None, None) => None,
        };
    }
    if turn.stage.is_none() {
        turn.stage = match (turn.took, &turn.named) {
            (Some(true), _) => Some(Stage::Took),
            (_, Some(_)) => Some(Stage::Named),
            _ => None,
        };
    }
    turn
}
