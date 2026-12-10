//! `quota` (protocol 22): what Claude Code's account has left.
//!
//! Claude Code has no command that prints its usage: `claude --help` of 2.1.73 names none,
//! and `/usage` is a command of its own window. Without a credential the driver knows two
//! things, and says only those:
//!
//! - Whose account Claude Code is signed in to, as `claude auth status --json` says it. Its
//!   `orgId` is the account's id, hashed ([`quota::account`]); its `email` is never read. Not
//!   signed in is `signed_out`.
//! - The newest refusal for quota that the driver read in a conversation. Claude Code writes
//!   which quota refused it (`quotaLimits`, `rejected`), and when that quota resets. Until
//!   then the account is `exhausted`. A refusal that says no time says nothing about when to
//!   ask again, so it is not kept.
//!
//! Every other time the account is `available` with no windows: Claude Code's 5-hour and
//! weekly counts are not here to read.

use std::path::Path;

use serde_json::Value;
use steery_driver_common::quota::{self, Refusals};
use steery_driver_common::signed::AGAIN;
use steery_sdk::wire::harness::{Failure, Quota, QuotaGroup, QuotaState};
use steery_sdk::{Error, refusal};

/// The one group of Claude Code: every model it runs spends the account that it is signed in
/// to.
const GROUP: &str = "claude";

/// What Claude Code writes where a service limited all its clients, not this account: that
/// is no quota of the account.
const NOT_YOURS: &str = "not your usage limit";

/// Whether a rate limit that Claude Code recorded is a refusal for the account's quota.
pub fn counts(failure: &Failure) -> bool {
    quota::is_quota(failure) && !failure.line.contains(NOT_YOURS)
}

/// `quota` for Claude Code with its configuration folder `root`: `no-binary` where `claude`
/// is not here, refused where `claude auth status` gave no answer. `refusals` are what the
/// driver read of the refusals of conversations.
pub async fn read(root: &Path, refusals: &Refusals) -> Result<Quota, Error> {
    if crate::binary().is_none() {
        return Err(Error::refused(
            refusal::NO_BINARY,
            "claude is not installed here",
        ));
    }
    let status = status().await.ok_or_else(|| {
        Error::refused(
            refusal::REFUSED,
            "claude auth status gave no answer about its sign-in",
        )
    })?;
    let standing = refusals.standing(quota::now()).map(|limit| limit.retry_at);
    Ok(Quota {
        groups: vec![group(&status, crate::drive::model_ids(root), standing)],
    })
}

/// What `claude auth status --json` says. It says not signed in only where it says so
/// twice: it did once while Claude Code was signed in (`steery_driver_common::signed`).
async fn status() -> Option<Value> {
    let first = crate::drive::auth_status(true).await?;
    if first.get("loggedIn").and_then(Value::as_bool) != Some(false) {
        return Some(first);
    }
    tokio::time::sleep(AGAIN).await;
    crate::drive::auth_status(true).await
}

/// The group that `status` and the refusal that stands, `standing` (when it lifts), make.
fn group(status: &Value, models: Vec<String>, standing: Option<u64>) -> QuotaGroup {
    let account = status
        .get("orgId")
        .and_then(Value::as_str)
        .and_then(|id| quota::account(&[id]));
    let signed_in = status.get("loggedIn").and_then(Value::as_bool) == Some(true);
    let (state, retry_at) = match standing {
        _ if !signed_in => (QuotaState::SignedOut, None),
        Some(retry_at) => (QuotaState::Exhausted, Some(retry_at)),
        None => (QuotaState::Available, None),
    };
    QuotaGroup {
        group: GROUP.into(),
        models,
        account,
        state,
        windows: Vec::new(),
        retry_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use steery_sdk::wire::harness::FailureKind;

    fn models() -> Vec<String> {
        ["opus", "sonnet"].map(String::from).to_vec()
    }

    #[test]
    fn a_signed_in_account_has_nothing_to_say_but_a_refusal_that_stands() {
        let status = json!({"loggedIn": true, "authMethod": "claude.ai", "orgId": "org-1",
            "email": "person@example.com", "subscriptionType": "max"});
        let free = group(&status, models(), None);
        assert_eq!(free.state, QuotaState::Available);
        assert!(free.windows.is_empty() && free.retry_at.is_none());
        assert_eq!(free.models, ["opus", "sonnet"]);
        assert_eq!(free.group, "claude");
        // `printf 'steery-quota:org-1' | shasum -a 256`
        assert_eq!(
            free.account.as_deref(),
            Some("da7d7801088580cdca306080f2c23930c6cc3ab50acbd5c762efb6c89db55ab4")
        );
        let refused = group(&status, models(), Some(1_790_000_000_000));
        assert_eq!(refused.state, QuotaState::Exhausted);
        assert_eq!(refused.retry_at, Some(1_790_000_000_000));
        // Nothing of the person leaves the group.
        let said = serde_json::to_string(&refused).unwrap();
        assert!(
            !said.contains("person@example.com") && !said.contains("org-1"),
            "{said}"
        );
    }

    #[test]
    fn a_driver_that_is_signed_out_has_no_limit_to_wait_for() {
        let status = json!({"loggedIn": false});
        let out = group(&status, models(), Some(1_790_000_000_000));
        assert_eq!(out.state, QuotaState::SignedOut);
        assert_eq!(out.retry_at, None);
        assert_eq!(out.account, None);
    }

    #[test]
    fn a_key_with_no_organization_names_no_account() {
        let status = json!({"loggedIn": true, "authMethod": "api_key"});
        assert_eq!(group(&status, models(), None).account, None);
        let email = json!({"loggedIn": true, "orgId": "someone@example.com"});
        assert_eq!(group(&email, models(), None).account, None);
    }

    #[test]
    fn a_service_that_limits_every_client_is_no_refusal_of_the_account() {
        let limit = |status, line: &str| Failure {
            kind: FailureKind::RateLimit,
            line: line.into(),
            service: true,
            http_status: status,
            code: Some("rate_limit".into()),
            retry_at: Some(1),
            provider: None,
            model: None,
            thinking: None,
        };
        assert!(counts(&limit(
            Some(429),
            "You've hit your weekly limit · resets 2am"
        )));
        assert!(!counts(&limit(
            Some(429),
            "API Error: Server is temporarily limiting requests (not your usage limit) · Retry in 3600s."
        )));
        assert!(!counts(&limit(Some(529), "Overloaded")));
    }
}
