//! Antigravity's own record of a conversation's steps, `<root>/conversations/<id>.db`: a row
//! each in `steps` (`idx`, `step_type`, `step_payload`, a protobuf). The transcript leaves
//! out the error that ends a turn: a model service's refusal (HTTP 429, a quota reached) is a
//! step only here, and `agy acp` answers its prompt `end_turn` (1.5.22, 2026-12-02). An
//! error the harness got past, `API error (attempt 1)`, is in both.
//!
//! The payload of an `ERROR_MESSAGE` step, as read: field 5 the step's metadata (5.1 its
//! created time: seconds, nanos; 5.6 queued/viewable time; 5.8 completed time; 5.32 tool
//! execution start time), field 24 the error (24.3: 1 the line the person reads, 2 the whole
//! line, 7 the HTTP status, 10 a detail each, JSON: `google.rpc.RetryInfo` `retryDelay`,
//! `google.rpc.ErrorInfo` `metadata.model`).

use std::collections::HashMap;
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

/// Maximum number of step indices bound in a single `WHERE idx IN (...)` timing query.
const TIMING_CHUNK: usize = 500;

fn open_ro(db: &Path) -> rusqlite::Result<Connection> {
    if !super::store::is_regular_non_symlink(db) {
        return Err(rusqlite::Error::InvalidPath(db.to_path_buf()));
    }
    let open = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    open.busy_timeout(Duration::from_secs(2))?;
    Ok(open)
}

/// The newest `USER_INPUT` step index recorded in `db`, or `None` when `db` holds none.
/// Used by `receipt/mark` when Antigravity pruned `brain/<id>/.system_generated/logs/transcript_full.jsonl`
/// while keeping the live conversation step database `<root>/conversations/<id>.db`.
pub(super) fn last_user_input_idx(db: &Path) -> Result<Option<u64>, Error> {
    let open = open_ro(db).map_err(|e| {
        steery_driver_common::outcome::unclassified(format!("cannot read {}: {e}", db.display()))
    })?;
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
    let open = open_ro(db).map_err(|e| {
        steery_driver_common::outcome::unclassified(format!("cannot read {}: {e}", db.display()))
    })?;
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

/// Execution timestamps of one step from its protobuf metadata (field 5) in
/// `<root>/conversations/<id>.db`, in milliseconds since 1970.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Timing {
    /// When the step began executing (field 5.32, falling back to field 5.6 when
    /// the step entered the run queue without starting execution).
    pub started: Option<u64>,
    /// When the step finished executing (field 5.8).
    pub completed: Option<u64>,
}

/// Lazily opened read-only SQLite connection shared across `errors` and `timings` queries
/// within a single `events::read` batch.
pub(super) struct Reader<'a> {
    path: Option<&'a Path>,
    conn: Option<Connection>,
    failed: bool,
    #[cfg(test)]
    opens: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(path: Option<&'a Path>) -> Self {
        Self {
            path,
            conn: None,
            failed: false,
            #[cfg(test)]
            opens: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn open_count(&self) -> usize {
        self.opens
    }

    fn connection(&mut self) -> Option<&Connection> {
        if self.conn.is_some() {
            return self.conn.as_ref();
        }
        if self.failed {
            return None;
        }
        let Some(path) = self
            .path
            .filter(|p| super::store::is_regular_non_symlink(p))
        else {
            self.failed = true;
            return None;
        };
        match open_ro(path) {
            Ok(conn) => {
                #[cfg(test)]
                {
                    self.opens += 1;
                }
                self.conn = Some(conn);
                self.conn.as_ref()
            }
            Err(_) => {
                self.failed = true;
                None
            }
        }
    }

    /// The `ERROR_MESSAGE` steps of `db` after step `after` and before step `before`, in order;
    /// none where the database is not there or does not read.
    pub(super) fn errors(&mut self, after: Option<u64>, before: Option<u64>) -> Vec<Errored> {
        let Some(db) = self.connection() else {
            return Vec::new();
        };
        query_errors(db, after, before).unwrap_or_default()
    }

    /// Execution timestamps for the exact step `indices` in this batch; empty where the
    /// database is not there, `indices` is empty, or the query does not read.
    pub(super) fn timings(&mut self, indices: &[u64]) -> HashMap<u64, Timing> {
        if indices.is_empty() {
            return HashMap::new();
        }
        let Some(db) = self.connection() else {
            return HashMap::new();
        };
        query_timings(db, indices).unwrap_or_default()
    }
}

fn query_errors(
    db: &Connection,
    after: Option<u64>,
    before: Option<u64>,
) -> rusqlite::Result<Vec<Errored>> {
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
}

fn query_timings(db: &Connection, indices: &[u64]) -> rusqlite::Result<HashMap<u64, Timing>> {
    let mut out = HashMap::with_capacity(indices.len());
    for chunk in indices.chunks(TIMING_CHUNK) {
        let mut sql = String::from("select idx, step_payload from steps where idx in (");
        for i in 0..chunk.len() {
            if i > 0 {
                sql.push(',');
            }
            sql.push('?');
        }
        sql.push(')');
        let mut statement = db.prepare(&sql)?;
        let params = rusqlite::params_from_iter(
            chunk
                .iter()
                .map(|&idx| i64::try_from(idx).unwrap_or(i64::MAX)),
        );
        let rows = statement.query_map(params, |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })?;
        for (index, payload) in rows.flatten() {
            if let (Ok(index), Some(payload)) = (u64::try_from(index), payload)
                && let Some(timing) = timing(&payload)
            {
                out.insert(index, timing);
            }
        }
    }
    Ok(out)
}

/// Execution timestamps from one step's protobuf payload (metadata field 5).
fn timing(payload: &[u8]) -> Option<Timing> {
    let step = fields(payload);
    let metadata = fields(bytes(&step, 5)?);
    let started = timestamp_ms(&metadata, 32).or_else(|| timestamp_ms(&metadata, 6));
    let completed = timestamp_ms(&metadata, 8);
    (started.is_some() || completed.is_some()).then_some(Timing { started, completed })
}

/// One `google.protobuf.Timestamp` subfield of step metadata, in milliseconds since 1970.
fn timestamp_ms(metadata: &[(u64, Field<'_>)], number: u64) -> Option<u64> {
    let time = fields(bytes(metadata, number)?);
    let secs = int(&time, 1)?;
    let nanos = int(&time, 2).unwrap_or(0);
    secs.checked_mul(1000)
        .and_then(|ms| ms.checked_add(nanos / 1_000_000))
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
        .and_then(|metadata| timestamp_ms(&metadata, 1))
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
        let transcript = store.transcript(id).unwrap();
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
        let db = store.steps(id).unwrap();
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

    fn timestamp_proto(secs: u64, nanos: u64) -> Vec<u8> {
        message(&[(1, Put::Int(secs)), (2, Put::Int(nanos))])
    }

    fn timed_step(
        created: (u64, u64),
        queued: Option<(u64, u64)>,
        started: Option<(u64, u64)>,
        completed: Option<(u64, u64)>,
    ) -> Vec<u8> {
        let c = timestamp_proto(created.0, created.1);
        let q = queued.map(|(s, n)| timestamp_proto(s, n));
        let st = started.map(|(s, n)| timestamp_proto(s, n));
        let co = completed.map(|(s, n)| timestamp_proto(s, n));
        let mut meta = vec![(1, Put::Bytes(&c))];
        if let Some(ref q) = q {
            meta.push((6, Put::Bytes(q)));
        }
        if let Some(ref co) = co {
            meta.push((8, Put::Bytes(co)));
        }
        if let Some(ref st) = st {
            meta.push((32, Put::Bytes(st)));
        }
        let metadata = message(&meta);
        message(&[(5, Put::Bytes(&metadata))])
    }

    #[test]
    fn step_db_timings_measure_execution_not_stream_or_queue_wait() {
        use steery_sdk::wire::harness::{Event, TurnState};

        let root =
            std::env::temp_dir().join(format!("steery-agy-step-timings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let id = "2a4e8c90-1234-4567-89ab-cdef01234567";
        let store = super::super::store::Store::new(&root);
        let transcript = store.transcript(id).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();

        // Base epoch: 2026-12-25T12:00:00Z = 1_798_199_999 + 1 = 1_798_200_000
        let base = super::super::events::millis("2026-12-25T12:00:00Z").unwrap() / 1000;
        assert_eq!(base, 1_798_200_000);

        let lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-25T12:00:00Z","content":"<USER_REQUEST>inspect and edit</USER_REQUEST>"}"#,
            // PLANNER_RESPONSE streams for 30s emitting 4 tool calls.
            r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T12:00:00Z","tool_calls":[{"name":"read_file","args":{"Path":"/a"}},{"name":"edit_file","args":{"Path":"/a"}},{"name":"call_mcp_tool","args":{"ServerName":"\"steery\"","ToolName":"\"instances_get\""}},{"name":"run_command","args":{"CommandLine":"cargo build"}}]}"#,
            // Step 2 (read_file): Created At during stream (+10s), actually runs +30.050s..+30.160s (110ms).
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T12:00:10Z","content":"Created At: 2026-12-25T12:00:10Z\nCompleted At: 2026-12-25T12:00:30Z\nfile contents"}"#,
            // Step 3 (edit_file): Created At during stream (+15s), queued +30.012s, runs sequentially +30.180s..+30.285s (105ms).
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T12:00:15Z","content":"Created At: 2026-12-25T12:00:15Z\nCompleted At: 2026-12-25T12:00:30Z\nedited"}"#,
            // Step 4 (INVALID): no 5.32 execution start, falls back to 5.6 queued start -> 5.8 completed (25ms).
            r#"{"step_index":4,"source":"MODEL","type":"GENERIC","status":"INVALID","created_at":"2026-12-25T12:00:20Z","content":"Created At: 2026-12-25T12:00:20Z\nCompleted At: 2026-12-25T12:00:30Z\ninvalid args"}"#,
            // Step 5 (RUNNING background command): DB later updates 5.8 to +270s; driver must ignore 5.8 for RUNNING.
            r#"{"step_index":5,"source":"MODEL","type":"GENERIC","status":"RUNNING","created_at":"2026-12-25T12:00:25Z","content":"Created At: 2026-12-25T12:00:25Z\nTool is running as a background task"}"#,
            // Follow-up answer at +32s proves step 5's +270s DB completion did not corrupt self.state.at.
            r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T12:00:32Z","content":"All done."}"#,
        ];
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

        let db = store.steps(id).unwrap();
        database(
            &db,
            &[
                (
                    2,
                    132,
                    timed_step(
                        (base + 10, 0),
                        Some((base + 30, 10_000_000)),
                        Some((base + 30, 50_000_000)),
                        Some((base + 30, 160_000_000)),
                    ),
                ),
                (
                    3,
                    132,
                    timed_step(
                        (base + 15, 0),
                        Some((base + 30, 12_000_000)),
                        Some((base + 30, 180_000_000)),
                        Some((base + 30, 285_000_000)),
                    ),
                ),
                (
                    4,
                    132,
                    timed_step(
                        (base + 20, 0),
                        Some((base + 30, 300_000_000)),
                        None,
                        Some((base + 30, 325_000_000)),
                    ),
                ),
                (
                    5,
                    132,
                    timed_step(
                        (base + 25, 0),
                        Some((base + 30, 330_000_000)),
                        Some((base + 30, 350_000_000)),
                        Some((base + 270, 0)),
                    ),
                ),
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

        let began: Vec<(&str, u64)> = read
            .events
            .iter()
            .filter_map(|e| match e {
                Event::CallBegan { at, call } => Some((call.id.as_str(), *at)),
                _ => None,
            })
            .collect();
        let ended: Vec<(&str, u64)> = read
            .events
            .iter()
            .filter_map(|e| match e {
                Event::CallEnded { at, id, .. } => Some((id.as_str(), *at)),
                _ => None,
            })
            .collect();

        let ms = |secs: u64, sub_ms: u64| (base + secs) * 1000 + sub_ms;
        assert_eq!(
            began,
            vec![
                ("2", ms(30, 50)),
                ("3", ms(30, 180)),
                ("4", ms(30, 300)),
                ("5", ms(30, 350)),
            ]
        );
        assert_eq!(
            ended,
            vec![
                ("2", ms(30, 160)),
                ("3", ms(30, 285)),
                ("4", ms(30, 325)),
                ("5", ms(30, 350)),
            ]
        );

        let turn_end = read
            .events
            .iter()
            .find_map(|e| match e {
                Event::TurnEnded { at, state, .. } => Some((*at, *state)),
                _ => None,
            })
            .unwrap();
        assert_eq!(turn_end, (ms(32, 0), TurnState::Finished));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn multi_batch_step_db_bounds_timings_shares_connection_and_caps_cursor_calls() {
        use steery_sdk::wire::harness::{Event, TurnState};

        let root = std::env::temp_dir().join(format!(
            "steery-agy-multi-batch-steps-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let id = "3b5f9d01-1234-4567-89ab-cdef01234567";
        let store = super::super::store::Store::new(&root);
        let transcript = store.transcript(id).unwrap();
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();

        let base = super::super::events::millis("2026-12-25T12:00:00Z").unwrap() / 1000;
        let big_content = "x".repeat(40_000);
        let planner_1 = serde_json::json!({
            "step_index": 1,
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "created_at": "2026-12-25T12:00:00Z",
            "tool_calls": [
                {"name": "write_file", "args": {"Path": "/repo/src/lib.rs", "Content": big_content, "Overwrite": true}},
                {"name": "read_file", "args": {"Path": "/repo/Cargo.toml"}}
            ]
        })
        .to_string();

        let lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-25T12:00:00Z","content":"<USER_REQUEST>write and read</USER_REQUEST>"}"#.to_owned(),
            planner_1,
            r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T12:00:05Z","content":"wrote file"}"#.to_owned(),
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T12:00:06Z","content":"cargo toml"}"#.to_owned(),
            // Gap at step 4 (ERROR_MESSAGE only in step DB) before next USER_INPUT at step 5.
            r#"{"step_index":5,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-25T12:00:15Z","content":"<USER_REQUEST>second</USER_REQUEST>"}"#.to_owned(),
            r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T12:00:16Z","tool_calls":[{"name":"read_file","args":{"Path":"/repo/README.md"}}]}"#.to_owned(),
            r#"{"step_index":7,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-25T12:00:17Z","content":"readme"}"#.to_owned(),
            r#"{"step_index":8,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T12:00:18Z","content":"finished"}"#.to_owned(),
        ];
        std::fs::write(&transcript, lines.join("\n") + "\n").unwrap();

        let db = store.steps(id).unwrap();
        database(
            &db,
            &[
                (
                    2,
                    132,
                    timed_step(
                        (base + 1, 0),
                        None,
                        Some((base + 5, 100_000_000)),
                        Some((base + 5, 250_000_000)),
                    ),
                ),
                (
                    3,
                    132,
                    timed_step(
                        (base + 2, 0),
                        None,
                        Some((base + 6, 10_000_000)),
                        Some((base + 6, 90_000_000)),
                    ),
                ),
                (4, ERROR_MESSAGE, quota(base + 10)),
                (
                    7,
                    132,
                    timed_step(
                        (base + 16, 0),
                        None,
                        Some((base + 17, 20_000_000)),
                        Some((base + 17, 80_000_000)),
                    ),
                ),
                // Future step outside batch 1..2 that must never be returned by bounded timings.
                (
                    99,
                    132,
                    timed_step(
                        (base + 90, 0),
                        None,
                        Some((base + 90, 0)),
                        Some((base + 91, 0)),
                    ),
                ),
            ],
        );

        // 1. Direct Reader check: timings() fetches ONLY the requested indices and shares one
        //    SQLite connection with errors().
        let mut reader = Reader::new(Some(&db));
        let only_two = reader.timings(&[2]);
        assert_eq!(only_two.len(), 1);
        assert!(only_two.contains_key(&2));
        assert!(!only_two.contains_key(&99));
        let errs = reader.errors(Some(3), Some(5));
        assert_eq!(errs.len(), 1);
        assert_eq!(errs[0].index, 4);
        assert_eq!(
            reader.open_count(),
            1,
            "timings and errors must share a single SQLite connection"
        );

        // 2. Multi-batch read with a small batch limit that cuts right after `planner_1`:
        //    - Page 1 holds pending `write_file` + `read_file` in `Cursor.st.calls`, with
        //      40 KiB `Content` capped so cursor stays small while preserving `Path`.
        //    - Page 2 reads `GENERIC` steps 2 & 3 AND the gap error at step 4 using <= 1 open.
        let (page1, opens1) = super::super::events::read_with_batch(
            &transcript,
            Some(&db),
            None,
            None,
            super::super::events::Settle::Ended,
            1024,
        )
        .unwrap();
        assert!(page1.more);
        assert_eq!(opens1, 0, "page 1 has no GENERIC steps or gaps so SQLite stays unopened");
        assert!(
            page1.cursor.len() < 3000,
            "serialized cursor must cap large Call.input payloads, got {} bytes",
            page1.cursor.len()
        );
        assert!(
            page1.cursor.contains("/repo/src/lib.rs"),
            "capped cursor must preserve Path metadata: {}",
            page1.cursor
        );

        let mut cursor = Some(page1.cursor);
        let mut all_events = page1.events;
        let mut pages = 1;
        while let Some(c) = cursor {
            let (page, opens) = super::super::events::read_with_batch(
                &transcript,
                Some(&db),
                Some(&c),
                None,
                super::super::events::Settle::Ended,
                600,
            )
            .unwrap();
            assert!(
                opens <= 1,
                "each read batch must open step DB at most once, opened {opens} times"
            );
            pages += 1;
            all_events.extend(page.events);
            cursor = page.more.then_some(page.cursor);
        }
        assert!(pages >= 3, "expected multi-batch pagination, got {pages} pages");

        let ms = |secs: u64, sub_ms: u64| (base + secs) * 1000 + sub_ms;
        let began: Vec<(&str, u64, Option<&str>)> = all_events
            .iter()
            .filter_map(|e| match e {
                Event::CallBegan { at, call } => {
                    Some((call.id.as_str(), *at, call.input["Path"].as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            began,
            vec![
                ("2", ms(5, 100), Some("/repo/src/lib.rs")),
                ("3", ms(6, 10), Some("/repo/Cargo.toml")),
                ("7", ms(17, 20), Some("/repo/README.md")),
            ]
        );
        let turns: Vec<TurnState> = all_events
            .iter()
            .filter_map(|e| match e {
                Event::TurnEnded { state, .. } => Some(*state),
                _ => None,
            })
            .collect();
        assert_eq!(turns, vec![TurnState::Failed, TurnState::Finished]);

        let _ = std::fs::remove_dir_all(&root);
    }
}
