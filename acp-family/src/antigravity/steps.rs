//! Antigravity's own record of a conversation's steps, `<root>/conversations/<id>.db`: a row
//! each in `steps` (`idx`, `step_type`, `step_payload`, a protobuf). The transcript leaves
//! out the error that ends a turn: a model service's refusal (HTTP 429, a quota reached) is a
//! step only here, and `agy acp` answers its prompt `end_turn` (1.5.22, 2026-12-02). An
//! error the harness got past, `API error (attempt 1)`, is in both.
//!
//! The payload of an `ERROR_MESSAGE` step, as read: field 5 the step's metadata (5.1 its
//! time: seconds, nanos), field 24 the error (24.3: 1 the line the person reads, 2 the whole
//! line, 7 the HTTP status, 10 a detail each, JSON: `google.rpc.RetryInfo` `retryDelay`,
//! `google.rpc.ErrorInfo` `metadata.model`).

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use steery_sdk::Error;
use steery_sdk::wire::harness::Failure;

/// The `step_type` of a `USER_INPUT` step in `<root>/conversations/<id>.db`.
pub(super) const USER_INPUT: i64 = 14;
/// The `step_type` of an `ERROR_MESSAGE` step.
const ERROR_MESSAGE: i64 = 17;

/// The newest `USER_INPUT` step index recorded in `db`, or `None` when `db` holds none.
/// Used by `receipt/mark` when Antigravity pruned `brain/<id>/.system_generated/logs/transcript_full.jsonl`
/// while keeping the live conversation step database `<root>/conversations/<id>.db`.
pub(super) fn last_user_input_idx(db: &Path) -> Result<Option<u64>, Error> {
    let open = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        steery_driver_common::outcome::unclassified(format!("cannot read {}: {e}", db.display()))
    })?;
    let _ = open.busy_timeout(Duration::from_secs(2));
    let max: Option<i64> = open
        .query_row(
            "select max(idx) from steps where step_type = ?1",
            [USER_INPUT],
            |row| row.get(0),
        )
        .map_err(|e| {
            steery_driver_common::outcome::unclassified(format!(
                "cannot read {}: {e}",
                db.display()
            ))
        })?;
    Ok(max.and_then(|idx| u64::try_from(idx).ok()))
}

/// The `USER_INPUT` payloads in `db` after `after` (inclusive-exclusive: `idx > after`), in order,
/// lossily decoded to UTF-8 so delivery markers (`steery-delivery:landing.<id>`) can be matched
/// even when the conversation's `brain/<id>/` transcript folder was pruned.
pub(super) fn user_inputs_after(db: &Path, after: Option<u64>) -> Result<Vec<String>, Error> {
    let open = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        steery_driver_common::outcome::unclassified(format!("cannot read {}: {e}", db.display()))
    })?;
    let _ = open.busy_timeout(Duration::from_secs(2));
    let mut statement = open
        .prepare("select step_payload from steps where step_type = ?1 and idx > ?2 order by idx")
        .map_err(|e| {
            steery_driver_common::outcome::unclassified(format!(
                "cannot read {}: {e}",
                db.display()
            ))
        })?;
    let after = after.map_or(-1, |idx| i64::try_from(idx).unwrap_or(i64::MAX));
    let rows = statement
        .query_map((USER_INPUT, after), |row| row.get::<_, Option<Vec<u8>>>(0))
        .map_err(|e| {
            steery_driver_common::outcome::unclassified(format!(
                "cannot read {}: {e}",
                db.display()
            ))
        })?;
    Ok(rows
        .flatten()
        .flatten()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .collect())
}

/// A model service's error, as a step of the conversation.
#[derive(Clone)]
pub(super) struct Errored {
    /// The step's index, as the transcript numbers its steps.
    pub index: u64,
    /// When it came, in milliseconds since 1970; 0 where the step says no time.
    pub at: u64,
    pub failure: Failure,
}

/// The `ERROR_MESSAGE` steps of `db` after step `after` and before step `before`, in order;
/// none where the database is not there or does not read.
pub(super) fn errors(db: &Path, after: Option<u64>, before: Option<u64>) -> Vec<Errored> {
    if !db.is_file() {
        return Vec::new();
    }
    let read = || -> rusqlite::Result<Vec<Errored>> {
        let db = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_secs(2))?;
        let mut statement = db.prepare(
            "select idx, step_payload from steps where step_type = ?1 and idx > ?2 and idx < ?3 \
             order by idx",
        )?;
        let after = after.map_or(-1, |after| i64::try_from(after).unwrap_or(i64::MAX));
        let before = before.map_or(i64::MAX, |before| i64::try_from(before).unwrap_or(i64::MAX));
        let rows = statement.query_map((ERROR_MESSAGE, after, before), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?;
        Ok(rows
            .flatten()
            .filter_map(|(index, payload)| {
                errored(u64::try_from(index).ok()?, &payload.unwrap_or_default())
            })
            .collect())
    };
    read().unwrap_or_default()
}

/// The error of one `ERROR_MESSAGE` step's payload; none where it names no line.
fn errored(index: u64, payload: &[u8]) -> Option<Errored> {
    let step = fields(payload);
    let error = fields(bytes(&fields(bytes(&step, 24)?), 3)?);
    let line = text(&error, 2)
        .or_else(|| text(&error, 1))
        .map(|text| first_line(&text))?;
    let at = bytes(&step, 5)
        .map(fields)
        .and_then(|metadata| bytes(&metadata, 1).map(fields))
        .and_then(|time| Some(int(&time, 1)? * 1000 + int(&time, 2).unwrap_or(0) / 1_000_000))
        .unwrap_or(0);
    let http_status = int(&error, 7)
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| (100..600).contains(status));
    // `RESOURCE_EXHAUSTED (code 429): …`
    let code = line
        .split_once(" (code ")
        .map(|(code, _)| code)
        .filter(|code| !code.is_empty() && code.chars().all(|c| c.is_ascii_uppercase() || c == '_'))
        .map(str::to_owned);
    let mut delay = None;
    let mut model = None;
    for detail in error.iter().filter(|(number, _)| *number == 10) {
        let Field::Bytes(detail) = detail.1 else {
            continue;
        };
        let Ok(detail) = serde_json::from_slice::<Value>(detail) else {
            continue;
        };
        delay = delay.or_else(|| seconds(detail["retryDelay"].as_str()?));
        model = model.or_else(|| {
            detail
                .pointer("/metadata/model")?
                .as_str()
                .map(str::to_owned)
        });
    }
    let retry_at = delay
        .filter(|_| at > 0)
        .map(|delay| at + (delay * 1000.0) as u64);
    Some(Errored {
        index,
        at,
        failure: Failure {
            kind: super::events::kind(http_status, code.as_deref()),
            service: http_status.is_some(),
            http_status,
            code,
            retry_at,
            provider: None,
            model,
            thinking: None,
            line,
        },
    })
}

/// A protobuf duration as JSON writes it: `11424.214305860s`.
fn seconds(said: &str) -> Option<f64> {
    said.strip_suffix('s')?
        .parse::<f64>()
        .ok()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_owned()
}

/// One field's value: a varint, or the bytes of a length-delimited field.
#[derive(Clone, Copy)]
enum Field<'a> {
    Int(u64),
    Bytes(&'a [u8]),
    Fixed,
}

/// The fields of one protobuf message, by number, in order; those before a malformed one.
fn fields(mut bytes: &[u8]) -> Vec<(u64, Field<'_>)> {
    let mut fields = Vec::new();
    while !bytes.is_empty() {
        let Some(key) = varint(&mut bytes) else {
            break;
        };
        let field = match key & 7 {
            0 => match varint(&mut bytes) {
                Some(value) => Field::Int(value),
                None => break,
            },
            1 | 5 => {
                let width = if key & 7 == 1 { 8 } else { 4 };
                let Some(rest) = bytes.get(width..) else {
                    break;
                };
                bytes = rest;
                Field::Fixed
            }
            2 => {
                let Some(length) = varint(&mut bytes).and_then(|n| usize::try_from(n).ok()) else {
                    break;
                };
                let (Some(value), Some(rest)) = (bytes.get(..length), bytes.get(length..)) else {
                    break;
                };
                bytes = rest;
                Field::Bytes(value)
            }
            _ => break,
        };
        fields.push((key >> 3, field));
    }
    fields
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn bytes<'a>(fields: &[(u64, Field<'a>)], number: u64) -> Option<&'a [u8]> {
    fields.iter().find_map(|(n, field)| match field {
        Field::Bytes(bytes) if *n == number => Some(*bytes),
        _ => None,
    })
}

fn int(fields: &[(u64, Field<'_>)], number: u64) -> Option<u64> {
    fields.iter().find_map(|(n, field)| match field {
        Field::Int(value) if *n == number => Some(*value),
        _ => None,
    })
}

fn text(fields: &[(u64, Field<'_>)], number: u64) -> Option<String> {
    bytes(fields, number)
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::to_owned)
        .filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::harness::FailureKind;

    /// A protobuf field: a varint, or bytes.
    enum Put<'a> {
        Int(u64),
        Bytes(&'a [u8]),
    }

    fn message(fields: &[(u64, Put<'_>)]) -> Vec<u8> {
        let mut out = Vec::new();
        let varint = |out: &mut Vec<u8>, mut value: u64| {
            while value >= 0x80 {
                out.push((value as u8) | 0x80);
                value >>= 7;
            }
            out.push(value as u8);
        };
        for (number, field) in fields {
            match field {
                Put::Int(value) => {
                    varint(&mut out, number << 3);
                    varint(&mut out, *value);
                }
                Put::Bytes(bytes) => {
                    varint(&mut out, number << 3 | 2);
                    varint(&mut out, bytes.len() as u64);
                    out.extend_from_slice(bytes);
                }
            }
        }
        out
    }

    /// The payload of a quota step at `seconds`, as Antigravity 1.5.22 writes it.
    fn quota(seconds: u64) -> Vec<u8> {
        let shown = "Individual quota reached. Please upgrade your subscription to increase \
                     your limits. Resets in 3h10m24s.";
        let whole = format!("RESOURCE_EXHAUSTED (code 429): {shown}");
        let time = message(&[(1, Put::Int(seconds)), (2, Put::Int(930_502_000))]);
        let metadata = message(&[(1, Put::Bytes(&time)), (3, Put::Int(5))]);
        let error = message(&[
            (1, Put::Bytes(shown.as_bytes())),
            (2, Put::Bytes(whole.as_bytes())),
            (7, Put::Int(429)),
            (
                10,
                Put::Bytes(
                    br#"{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED","metadata":{"model":"gemini-4-neon-xhigh"}}"#,
                ),
            ),
            (
                10,
                Put::Bytes(
                    br#"{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"11424.214305860s"}"#,
                ),
            ),
        ]);
        let step = message(&[(3, Put::Bytes(&error)), (5, Put::Int(1))]);
        message(&[
            (1, Put::Int(17)),
            (4, Put::Int(3)),
            (5, Put::Bytes(&metadata)),
            (24, Put::Bytes(&step)),
        ])
    }

    /// A conversation's step database at `db`, with `steps` (index, type, payload).
    fn database(db: &Path, steps: &[(u64, i64, Vec<u8>)]) {
        let _ = std::fs::remove_file(db);
        std::fs::create_dir_all(db.parent().unwrap()).unwrap();
        let connection = Connection::open(db).unwrap();
        connection
            .execute(
                "create table steps (idx integer primary key, step_type integer not null, \
                 step_payload blob)",
                (),
            )
            .unwrap();
        for (index, kind, payload) in steps {
            connection
                .execute(
                    "insert into steps (idx, step_type, step_payload) values (?1, ?2, ?3)",
                    (*index as i64, kind, payload),
                )
                .unwrap();
        }
    }

    #[test]
    fn a_quota_step_reads_as_a_rate_limit_with_its_reset() {
        let errored = errored(3, &quota(1_796_199_401)).unwrap();
        assert_eq!(errored.at, 1_796_199_401_930);
        let failure = errored.failure;
        assert_eq!(failure.kind, FailureKind::RateLimit);
        assert_eq!(failure.http_status, Some(429));
        assert_eq!(failure.code.as_deref(), Some("RESOURCE_EXHAUSTED"));
        assert_eq!(failure.model.as_deref(), Some("gemini-4-neon-xhigh"));
        assert_eq!(failure.retry_at, Some(1_796_199_401_930 + 11_424_214));
        assert!(failure.service);
        assert!(
            failure
                .line
                .starts_with("RESOURCE_EXHAUSTED (code 429): Individual quota")
        );
    }

    #[test]
    fn errors_the_transcript_leaves_out_end_their_turns_failed() {
        use steery_sdk::wire::harness::{Event, HookRead, TurnState};
        // As `agy acp` 1.5.22 left a turn on 2026-12-02: the prompt, two hooks' messages,
        // the quota error (step 3) only in the database; Steery's next prompt (step 4) and
        // its error (step 5), the conversation's newest step, likewise.
        let root = std::env::temp_dir().join(format!("steery-agy-steps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let id = "7e1e968f-58b7-4b89-8870-feefdf24a541";
        let store = super::super::store::Store::new(&root);
        let transcript = store.transcript(id);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        let step = |index: u64, kind: &str| {
            format!(
                r#"{{"step_index":{index},"source":"USER_EXPLICIT","type":"{kind}","status":"DONE","created_at":"2026-12-02T08:16:4{index}Z","content":"<USER_REQUEST>words {index}</USER_REQUEST>"}}"#
            )
        };
        let lines = [
            step(0, "USER_INPUT"),
            step(1, "SYSTEM_MESSAGE"),
            step(2, "SYSTEM_MESSAGE"),
            step(4, "USER_INPUT"),
        ];
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();
        let db = store.steps(id);
        database(
            &db,
            &[
                (3, ERROR_MESSAGE, quota(1_796_199_401)),
                (5, ERROR_MESSAGE, quota(1_796_199_402)),
            ],
        );

        let read = super::super::events::read(
            &transcript,
            Some(&db),
            None,
            None,
            super::super::events::Settle::Ended,
        )
        .unwrap();
        let ended: Vec<_> = read
            .events
            .iter()
            .filter_map(|event| match event {
                Event::TurnEnded {
                    turn,
                    state,
                    failure,
                    ..
                } => Some((turn.clone(), *state, failure.clone())),
                _ => None,
            })
            .collect();
        let [
            (first, first_state, Some(first_failure)),
            (second, second_state, Some(_)),
        ] = ended.as_slice()
        else {
            panic!("two failed turns: {ended:?}");
        };
        assert_eq!(
            (
                first.as_deref(),
                *first_state,
                second.as_deref(),
                *second_state
            ),
            (Some("0"), TurnState::Failed, Some("4"), TurnState::Failed)
        );
        assert_eq!(first_failure.kind, FailureKind::RateLimit);
        assert_eq!(first_failure.retry_at, Some(1_796_199_401_930 + 11_424_214));

        // A window's `Stop` hook names only that an error ended the turn: the conversation
        // says which, and when the quota resets.
        let document =
            format!(r#"{{"conversationId":"{id}","terminationReason":"ERROR","error":"quota"}}"#);
        let moment = super::super::hooks::read(
            &store,
            &[],
            HookRead {
                event: "Stop".into(),
                document,
                env: Default::default(),
            },
        )
        .unwrap()
        .moment
        .unwrap();
        let failure = moment.failure.unwrap();
        assert_eq!(failure.kind, FailureKind::RateLimit);
        assert_eq!(failure.retry_at, Some(1_796_199_402_930 + 11_424_214));
        let _ = std::fs::remove_dir_all(&root);
    }
}
