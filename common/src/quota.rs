//! What the account of a harness has left (`quota`, protocol 22). A driver takes it only from
//! the harness's own command, or from a refusal for quota that the harness already showed it.
//! It reads no credential for it. Each driver says it as `QuotaGroup`s. What the groups share
//! is here: the hash of an account, a window from what the harness counted, the state that
//! the windows make, and the newest refusal for quota that a driver saw ([`Refusals`]).

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use steery_sdk::wire::harness::{Event, Failure, FailureKind, QuotaState, QuotaWindow};

/// What goes before a vendor's account id in the hash (PROTOCOL.md §4.2, `quota`).
const SALT: &str = "steery-quota:";

/// A group with this much left, or less, in one window reads `low`.
pub const LOW_PCT: u8 = 20;

/// How long a driver gives the usage command of a harness: `quota` has 30 s (PROTOCOL.md §9),
/// and the driver needs the rest to list the models of its harness.
pub const WITHIN: Duration = Duration::from_secs(20);

/// The `account` of a group: the lowercase hex SHA-256 of [`SALT`] and the first of `ids` that
/// is the vendor's own id of the account. None where there is none. An email is no id here: it
/// names a person, and nothing of it leaves the probe, not even hashed.
pub fn account(ids: &[&str]) -> Option<String> {
    let id = ids
        .iter()
        .map(|id| id.trim())
        .find(|id| !id.is_empty() && !id.contains('@'))?;
    let digest = Sha256::digest([SALT.as_bytes(), id.as_bytes()].concat());
    Some(format!("{digest:x}"))
}

/// A window of `id` with `left` of its allowance left, from 0 to 1 (more or less is cut to
/// that). None where `left` is no number.
pub fn window(id: impl Into<String>, left: f64, resets_at: Option<u64>) -> Option<QuotaWindow> {
    left.is_finite().then(|| QuotaWindow {
        id: id.into(),
        left_pct: (left.clamp(0.0, 1.0) * 100.0).round() as u8,
        resets_at,
    })
}

/// What `windows` make of an account: `exhausted` where one has nothing left, `low` where the
/// least left is [`LOW_PCT`] or less, else `available`, which is also all that no window says.
pub fn state(windows: &[QuotaWindow]) -> QuotaState {
    match windows.iter().map(|window| window.left_pct).min() {
        Some(0) => QuotaState::Exhausted,
        Some(least) if least <= LOW_PCT => QuotaState::Low,
        _ => QuotaState::Available,
    }
}

/// When an account with nothing left in some of `windows` takes work again: when the last of
/// those windows resets. None where one of them says no time.
pub fn resets(windows: &[QuotaWindow]) -> Option<u64> {
    windows
        .iter()
        .filter(|window| window.left_pct == 0)
        .map(|window| window.resets_at)
        .try_fold(None, |latest: Option<u64>, at| {
            at.map(|at| latest.max(Some(at)))
        })
        .flatten()
}

/// The time now, in milliseconds since 1970.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
        .unwrap_or_default()
}

/// A refusal for quota: when the group takes work again, and whose it is as the harness said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit {
    pub retry_at: u64,
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// The newest refusal for quota that the driver saw in the events it answered. A conversation
/// that the harness refused for quota says when the limit lifts, and what a driver read of it
/// stays true until then. A refusal with no time says nothing about when to ask again, so it
/// is not kept.
#[derive(Default)]
pub struct Refusals(Mutex<Option<Limit>>);

impl Refusals {
    /// Keeps the refusal that lifts last among the rate limits of `events` that `counts` as
    /// a limit of the account: a service that limits all its clients is not one. Where none
    /// lifts later than the one kept, it stays.
    pub fn note(&self, events: &[Event], counts: impl Fn(&Failure) -> bool) {
        let newest = events
            .iter()
            .filter_map(|event| match event {
                Event::TurnEnded {
                    failure: Some(failure),
                    ..
                } if failure.kind == FailureKind::RateLimit && counts(failure) => Some(Limit {
                    retry_at: failure.retry_at?,
                    provider: failure.provider.clone(),
                    model: failure.model.clone(),
                }),
                _ => None,
            })
            .max_by_key(|limit| limit.retry_at);
        let Some(newest) = newest else {
            return;
        };
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if kept
            .as_ref()
            .is_none_or(|kept| newest.retry_at > kept.retry_at)
        {
            *kept = Some(newest);
        }
    }

    /// The refusal that has not lifted at `now`, if the driver saw one.
    pub fn standing(&self, now: u64) -> Option<Limit> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .filter(|limit| limit.retry_at > now)
    }
}

/// Whether a rate limit is one of the account's: the service refused this account, not every
/// client at once (a 503 or 529).
pub fn is_quota(failure: &Failure) -> bool {
    !matches!(failure.http_status, Some(500..=599))
}

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::harness::TurnState;

    #[test]
    fn an_account_is_the_salted_hash_of_an_id_that_is_no_email() {
        // `printf 'steery-quota:org-1' | shasum -a 256`
        assert_eq!(
            account(&["org-1"]).as_deref(),
            Some("da7d7801088580cdca306080f2c23930c6cc3ab50acbd5c762efb6c89db55ab4")
        );
        assert_eq!(account(&["org-1"]), account(&[" org-1 "]));
        assert_eq!(account(&["a@b.example", "", "org-1"]), account(&["org-1"]));
        assert_eq!(account(&["a@b.example"]), None);
        assert_eq!(account(&["  ", ""]), None);
        assert_eq!(account(&[]), None);
    }

    #[test]
    fn a_window_is_a_whole_percent_and_never_a_non_number() {
        let left = |left: f64| window("5h", left, None).map(|window| window.left_pct);
        assert_eq!(left(0.0), Some(0));
        assert_eq!(left(0.964760422706604), Some(96));
        assert_eq!(left(0.9969801306724548), Some(100));
        assert_eq!(left(1.7), Some(100));
        assert_eq!(left(-0.2), Some(0));
        assert_eq!(left(f64::NAN), None);
        assert_eq!(left(f64::INFINITY), None);
    }

    fn windows(left: &[(u8, Option<u64>)]) -> Vec<QuotaWindow> {
        left.iter()
            .map(|(left_pct, resets_at)| QuotaWindow {
                id: "w".into(),
                left_pct: *left_pct,
                resets_at: *resets_at,
            })
            .collect()
    }

    #[test]
    fn the_least_left_in_a_window_makes_the_state() {
        assert_eq!(state(&[]), QuotaState::Available);
        assert_eq!(
            state(&windows(&[(100, None), (64, None)])),
            QuotaState::Available
        );
        assert_eq!(
            state(&windows(&[(100, None), (21, None)])),
            QuotaState::Available
        );
        assert_eq!(state(&windows(&[(100, None), (20, None)])), QuotaState::Low);
        assert_eq!(
            state(&windows(&[(0, None), (80, None)])),
            QuotaState::Exhausted
        );
    }

    #[test]
    fn an_account_takes_work_again_when_the_last_empty_window_resets() {
        assert_eq!(
            resets(&windows(&[(0, Some(7)), (0, Some(9)), (50, Some(99))])),
            Some(9)
        );
        assert_eq!(resets(&windows(&[(0, Some(7)), (0, None)])), None);
        assert_eq!(resets(&windows(&[(40, Some(7))])), None);
    }

    fn failure(kind: FailureKind, status: Option<u16>, retry_at: Option<u64>) -> Event {
        Event::TurnEnded {
            at: 1,
            turn: None,
            state: TurnState::Failed,
            failure: Some(Failure {
                kind,
                line: "limited".into(),
                service: true,
                http_status: status,
                code: None,
                retry_at,
                provider: Some("anthropic".into()),
                model: None,
                thinking: None,
            }),
        }
    }

    #[test]
    fn the_refusal_that_lifts_last_stands_until_it_lifts() {
        let refusals = Refusals::default();
        assert_eq!(refusals.standing(0), None);
        refusals.note(
            &[
                failure(FailureKind::RateLimit, Some(429), Some(500)),
                failure(FailureKind::RateLimit, Some(429), None),
                failure(FailureKind::SignIn, Some(401), Some(900)),
                failure(FailureKind::RateLimit, Some(529), Some(800)),
            ],
            is_quota,
        );
        let standing = refusals.standing(100).expect("a limit lifts at 500");
        assert_eq!(standing.retry_at, 500);
        assert_eq!(standing.provider.as_deref(), Some("anthropic"));
        assert_eq!(refusals.standing(500), None, "it lifted");
        // An older one never replaces it.
        refusals.note(
            &[failure(FailureKind::RateLimit, None, Some(300))],
            is_quota,
        );
        assert_eq!(
            refusals.standing(100).map(|limit| limit.retry_at),
            Some(500)
        );
        refusals.note(
            &[failure(FailureKind::RateLimit, None, Some(700))],
            is_quota,
        );
        assert_eq!(
            refusals.standing(100).map(|limit| limit.retry_at),
            Some(700)
        );
        // The caller names what is no limit of the account.
        let none = Refusals::default();
        none.note(
            &[failure(FailureKind::RateLimit, Some(429), Some(500))],
            |_| false,
        );
        assert_eq!(none.standing(0), None);
    }
}
