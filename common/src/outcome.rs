//! Protocol 26's typed outcomes (`steery_sdk::refusal::Outcome`), made once from what a
//! driver already classifies. A driver's turn follower still names a failure with the words
//! of 23 (`refused`, `ended.error`); [`turn_line`] says that line in the shape of the
//! protocol picked, so the classification lives in one place per driver and its shape here.
//! Where a driver has no word of its own for a harness's failure line,
//! [`steery_sdk::refusal::classify`] reads one from the line's words.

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

/// A refusal for a harness's own failure `line`, of the word that its words say
/// ([`steery_sdk::refusal::classify`]), else `unclassified`.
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

/// The word of protocol 26 that a word a driver's classifier said, `said`, means. A driver
/// says `gone` itself, and only where the harness's own store has no such conversation; a
/// `not-found` that no lookup made is no `gone`. So `not-found`, `refused` and `no-session`
/// (the harness named no conversation, which 26 has no word for) are `unclassified`, and
/// `harness-busy` and `held` are `busy`. Any other word that 26 does not have is kept
/// verbatim, as an unknown word at layer `unknown`: it is never folded into another word.
pub fn word(said: &str) -> Word {
    match said {
        "harness-busy" | "held" => Word::Busy,
        "not-found" | "refused" | "no-session" => Word::Unclassified,
        other => Word::read(other),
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
/// and model. A driver's own word wins; where it has none (`unclassified`), the SDK classifier
/// ([`steery_sdk::refusal::classify`]) reads one from the line's words. A status or retry time
/// that `failure` does not type is read from the line. A `limited` that a 5xx answered is the
/// provider's, `unavailable`. A `limited` or `unavailable` names what `spent` says: its vendor
/// and model, and a `limited` its bucket. An `offline` says only its cause, which the server
/// shows verbatim. A `busy` the driver read in a line names no holder it can tell: `unknown`.
pub fn of(word: Word, line: &str, failure: Option<&Failure>, spent: &Spent) -> Outcome {
    let line = failure
        .map(|failure| failure.line.as_str())
        .filter(|said| !said.trim().is_empty())
        .unwrap_or(line);
    let code = failure.and_then(|failure| failure.code.as_deref());
    let status = failure
        .and_then(|failure| failure.http_status)
        .or_else(|| refusal::http_status(line));
    let mut outcome = match word {
        Word::Unclassified => refusal::classify(line, code, status),
        word => {
            let word = match (word, status) {
                (Word::Limited, Some(500..=599)) => Word::Unavailable,
                (word, _) => word,
            };
            let (layer, said) = match word {
                Word::Offline => refusal::unreachable(line)
                    .map_or((word.layer(), line), |cut| (cut.layer, cut.cause)),
                _ => (word.layer(), line),
            };
            let mut outcome = Outcome {
                handed: word.handed(),
                layer,
                evidence: Evidence::new(said),
                word,
            };
            outcome.evidence.status = status;
            outcome.evidence.vendor_code = code.filter(|code| !code.is_empty()).map(str::to_owned);
            if outcome.word == Word::ContextFull {
                outcome.evidence.context = refusal::context_sizes(line);
            }
            outcome
        }
    };
    let retry_at = failure.and_then(|failure| failure.retry_at).or_else(|| {
        matches!(outcome.word, Word::Limited | Word::Unavailable)
            .then(|| refusal::retry_after(line))
            .flatten()
            .and_then(|after| crate::quota::now().checked_add(after))
    });
    let spends = matches!(outcome.word, Word::Limited | Word::Unavailable);
    outcome.evidence.retry_at = retry_at;
    outcome.evidence.vendor = spent.vendor.clone().filter(|_| spends);
    outcome.evidence.bucket = spent
        .bucket
        .clone()
        .filter(|_| outcome.word == Word::Limited);
    outcome.evidence.vendor_model = spent
        .vendor_model
        .clone()
        .filter(|_| spends)
        .or_else(|| failure.and_then(|failure| failure.model.clone()));
    if outcome.word == Word::Busy {
        outcome.evidence.holder = Some(BusyHolder::Unknown);
    }
    outcome
}

/// `turn` as the protocol `picked` says it, the line `raw` read. Before 26, a word of 26 that
/// a classifier said (`gone`) is said as the word of 23 that stands for it (`not-found`),
/// `ended` names no model (`vendor_model` is 26's), and the rest is as the driver made it.
/// From 26, its `refused` becomes `outcome`, `ended.error`
/// becomes `ended.outcome` (the driver's word for the line or the harness's recorded failure,
/// the more specific first, else the word the line's words say,
/// [`steery_sdk::refusal::classify`]), and a line that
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
            && let word @ (Word::Gone | Word::Busy | Word::Unclassified) = Word::read(said)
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
        spent.vendor_model = turn
            .ended
            .as_ref()
            .and_then(|ended| ended.vendor_model.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_28_4_refusal_classification_and_word_mapping() {
        // v28.3.1 upstreamed refusal rules through steery_sdk::refusal::classify.
        assert_eq!(
            of(
                Word::Unclassified,
                "unknown provider for model claude-sonnet-5-6",
                None,
                &Spent::default(),
            )
            .word,
            Word::Unavailable
        );
        for line in [
            "HTTP 408 Request Timeout",
            r#"{"error":{"code":"request_timeout"}}"#,
            "stream disconnected before completion",
        ] {
            assert_eq!(
                of(Word::Unclassified, line, None, &Spent::default()).word,
                Word::Offline,
                "{line}"
            );
        }

        // Canonical v28.4 refusal words map cleanly in word() and turn_line().
        assert_eq!(word(refusal::BUSY), Word::Busy);
        assert_eq!(word(refusal::UNCLASSIFIED), Word::Unclassified);
        assert_eq!(word(refusal::GONE), Word::Gone);
        assert_eq!(word("harness-busy"), Word::Busy);
        assert_eq!(word("refused"), Word::Unclassified);

        let out = turn_line(
            steery_sdk::OUTCOMES,
            "busy: another turn holds it",
            TurnLine {
                refused: Some(refusal::BUSY.into()),
                ..TurnLine::default()
            },
            None,
            |_| Spent::default(),
        );
        assert_eq!(out.outcome.as_ref().map(|o| &o.word), Some(&Word::Busy));

        let pre26 = turn_line(
            25,
            "busy: another turn holds it",
            TurnLine {
                refused: Some(refusal::BUSY.into()),
                ..TurnLine::default()
            },
            None,
            |_| Spent::default(),
        );
        assert_eq!(pre26.refused.as_deref(), Some("harness-busy"));
    }
}
