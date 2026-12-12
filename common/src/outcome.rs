//! Protocol 24's typed outcomes (`steery_sdk::refusal::Outcome`), made once from what a
//! driver already classifies. A driver's turn follower still names a failure with the words
//! of 23 (`refused`, `ended.error`); [`turn_line`] says that line in the shape of the
//! protocol picked, so the classification lives in one place per driver and its shape here.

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
/// and model. A `limited` that a 5xx answered is the provider's, `unavailable`. A `busy` the
/// driver read in a line names no holder it can tell: `unknown`.
pub fn of(word: Word, line: &str, failure: Option<&Failure>) -> Outcome {
    let status = failure.and_then(|failure| failure.http_status);
    let word = match (word, status) {
        (Word::Limited, Some(500..=599)) => Word::Unavailable,
        (word, _) => word,
    };
    let line = failure
        .map(|failure| failure.line.as_str())
        .filter(|said| !said.trim().is_empty())
        .unwrap_or(line);
    let mut outcome = Outcome::new(word, line);
    if let Some(failure) = failure {
        outcome.evidence = Evidence {
            status,
            vendor_code: failure.code.clone(),
            retry_at: failure.retry_at,
            vendor_model: failure.model.clone(),
            ..outcome.evidence
        };
    }
    if outcome.word == Word::Busy {
        outcome.evidence.holder = Some(BusyHolder::Unknown);
    }
    outcome
}

/// `turn` as the protocol `picked` says it, the line `raw` read. Before 24, a word of 24 that
/// a classifier said (`gone`) is said as the word of 23 that stands for it (`not-found`), and
/// the rest is as the driver made it. From 24, its `refused` becomes `outcome`, `ended.error`
/// becomes `ended.outcome` (the word that the line or the harness's recorded failure says,
/// else `unclassified`), and a line that names the conversation or shows the words taken
/// says that `stage`. An end with no line and no recorded failure says no outcome: the driver
/// does not know one. `failure` is the one the driver read in the line itself, where its
/// events do not carry it.
pub fn turn_line(picked: u32, raw: &str, mut turn: TurnLine, failure: Option<Failure>) -> TurnLine {
    if picked < steery_sdk::OUTCOMES {
        if let Some(said) = turn.refused.as_mut()
            && !refusal::ONLY_23.contains(&said.as_str())
            && let word @ Word::Gone = Word::read(said, steery_sdk::OUTCOMES)
        {
            *said = word.said_in_23(None).to_owned();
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
    let said = turn.refused.take().map(|said| word(&said));
    let error = turn.ended.as_mut().and_then(|ended| ended.error.take());
    let line = error.as_deref().unwrap_or(raw);
    if let Some(word) = &said {
        turn.outcome = Some(of(word.clone(), line, failure.as_ref()));
    }
    if let Some(ended) = turn.ended.as_mut()
        && ended.state != TurnState::Finished
    {
        let classified = said.or_else(|| failure.as_ref().map(kind_word));
        ended.outcome = match (classified, &error) {
            (Some(word), _) => Some(of(word, line, failure.as_ref())),
            (None, Some(error)) => Some(of(Word::Unclassified, error, None)),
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
