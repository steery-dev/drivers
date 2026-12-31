//! `quota` (protocol 22): what the accounts of omp and pi have left.
//!
//! omp has a command for it. `omp usage --json` asks each provider that has a usage endpoint
//! for every signed-in account: `{"reports": [{"provider", "limits": [{"scope", "window",
//! "amount", "status"}], "metadata"}], "accountsWithoutUsage": […], "disabledCredentials":
//! […]}`. A report is one account of one provider, with its counted windows (`window`'s
//! `durationMs` and `resetsAt`, `amount`'s fraction used). A credential with no usage
//! endpoint is `accountsWithoutUsage`. A login that omp could not refresh is
//! `disabledCredentials`: that account is signed out. pi has no such command.
//!
//! Where a provider says no count, the account is `available` with no windows, unless the
//! driver read a refusal for quota of that provider that has not lifted yet: its `retry_at`
//! ([`quota::Refusals`]). Each group's models are the ones `models` lists for its provider.
//! The account is hashed from the id that the harness's output holds ([`quota::account`]):
//! the organization's, which `claude auth status` also says, so a Claude account that two
//! harnesses use hashes alike; else the account's own. An email is never an id.

use std::path::Path;

use serde_json::Value;
use steery_driver_common::program::{ask_within, helper};
use steery_driver_common::quota::{self, Limit, Refusals, WITHIN};
use steery_sdk::Error;
use steery_sdk::wire::capacity::{
    Account, AccountKind, Bucket, BucketModels, Capacity, Identity, SignedIn,
};
use steery_sdk::wire::harness::{Model, Quota, QuotaGroup, QuotaState, QuotaWindow};

use crate::harness::Harness;
use crate::models::{self, Catalog};

const HOUR: u64 = 3_600_000;

/// `quota` for `harness`, whose files are in `root`: `no-binary` where it is not here,
/// refused with why where `omp usage` gave no JSON. `refusals` are what the driver read of the
/// refusals of conversations.
pub async fn read(
    harness: Harness,
    root: &Path,
    catalog: &Catalog,
    refusals: &Refusals,
) -> Result<Quota, Error> {
    let binary = harness.need_binary()?;
    let (usage, listed) = tokio::join!(usage(harness, &binary), catalog.known(harness, root));
    Ok(Quota {
        groups: groups(usage?.as_ref(), &listed, refusals.standing(quota::now())),
    })
}

/// `capacity` (protocol 26) for `harness`, whose files are in `root`: every model `models`
/// lists, each with its road, its provider as vendor and its id under that provider as the
/// vendor's id; one identity per account that `omp usage` names (its organization's id, else
/// its own), with a bucket for each allowance whose windows it counted; and one identity with
/// no account and no bucket for each other provider of the list. pi has no usage command, so
/// all its identities read `unknown`. A refusal for quota is the turn's `limited` outcome, not
/// a bucket. Each model whose provider has an address ([`models::address`]) says whether the
/// harness reaches it through the harness's own proxy ([`models::proxies`]); each address is
/// probed while the harness lists and counts.
pub async fn capacity(
    harness: Harness,
    home: &Path,
    root: &Path,
    catalog: &Catalog,
) -> Result<Capacity, Error> {
    use steery_driver_common::access::endpoint;
    let binary = harness.need_binary()?;
    let addresses = models::addresses(harness, root);
    let proxies = models::proxies(harness, home, root);
    let (usage, listed) = tokio::join!(
        usage(harness, &binary),
        catalog.list_at(harness, home, root, addresses.as_ref()),
    );
    // Custom proxy-only bundles (e.g. `models.yml` without OAuth credentials) may have no
    // `omp usage` data or fail usage polling while still listing valid models; keep the model
    // catalog instead of discarding capacity outright.
    let listed = listed?;
    let usage = match usage {
        Ok(value) => value,
        Err(_) if !listed.models.is_empty() => None,
        Err(err) => return Err(err),
    };
    let endpoint_of = |model: &Model| {
        endpoint(models::address(addresses.as_ref()?, model)?)
    };
    let reaches =
        steery_driver_common::reach::of(listed.models.iter().filter_map(&endpoint_of), &proxies)
            .await;
    let identities = identities(usage.as_ref(), &listed.models);
    Ok(Capacity {
        models: listed
            .models
            .into_iter()
            .map(|model| {
                let provider = model.provider.clone().filter(|provider| token(provider));
                let id = provider
                    .as_deref()
                    .and_then(|provider| vendor_model(provider, &model.model));
                let reach = endpoint_of(&model).and_then(|endpoint| reaches.get(&endpoint).cloned());
                steery_driver_common::capacity::model(model, provider, id, reach)
            })
            .collect(),
        identities,
        watch: listed.watch,
    })
}

/// Whether a provider's name can be a vendor: a lowercase token.
fn token(provider: &str) -> bool {
    !provider.is_empty()
        && provider
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The id under `provider` of the model the harness spells `model` (`anthropic/claude-x`).
fn vendor_model(provider: &str, model: &str) -> Option<String> {
    model
        .strip_prefix(provider)
        .and_then(|id| id.strip_prefix('/'))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

/// The identities of omp's usage report, and one unknown identity for each other provider of
/// `listed`.
fn identities(usage: Option<&Value>, listed: &[Model]) -> Vec<Identity> {
    let mut identities: Vec<Identity> = Vec::new();
    let rows = |key: &str| -> Vec<&Value> {
        usage
            .and_then(|usage| usage.get(key))
            .and_then(Value::as_array)
            .map(|rows| rows.iter().collect())
            .unwrap_or_default()
    };
    for report in rows("reports") {
        let Some(provider) = report
            .get("provider")
            .and_then(Value::as_str)
            .filter(|provider| token(provider))
        else {
            continue;
        };
        let scopes: Vec<&Value> = report
            .get("limits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|limit| limit.get("scope"))
            .collect();
        let ids = ids_of(report.get("metadata"), &scopes);
        identities.push(Identity {
            vendor: provider.to_owned(),
            account: account(provider, &ids),
            signed_in: SignedIn::Yes,
            signed_in_at: None,
            buckets: from_report(report, listed)
                .into_iter()
                .filter_map(|group| bucket(provider, group))
                .collect(),
        });
    }
    for (key, signed_in) in [
        ("accountsWithoutUsage", SignedIn::Yes),
        ("disabledCredentials", SignedIn::No),
    ] {
        for credential in rows(key) {
            let Some(provider) = credential
                .get("provider")
                .and_then(Value::as_str)
                .filter(|provider| token(provider))
            else {
                continue;
            };
            identities.push(Identity {
                vendor: provider.to_owned(),
                account: account(provider, &ids_of(Some(credential), &[])),
                signed_in,
                signed_in_at: None,
                buckets: Vec::new(),
            });
        }
    }
    for provider in providers(listed) {
        if token(provider) && !identities.iter().any(|known| known.vendor == provider) {
            identities.push(Identity {
                vendor: provider.to_owned(),
                account: None,
                signed_in: SignedIn::Unknown,
                signed_in_at: None,
                buckets: Vec::new(),
            });
        }
    }
    identities
}

/// The account at `provider` of the first of `ids`.
fn account(provider: &str, ids: &[(String, AccountKind)]) -> Option<Account> {
    let ids: Vec<(&str, AccountKind)> = ids.iter().map(|(id, kind)| (id.as_str(), *kind)).collect();
    steery_driver_common::capacity::account(provider, &ids)
}

/// A group of a usage report as a bucket, vendor first: the provider's own windows are
/// `<provider>:shared`, spent by every model of the account; a family's are
/// `<provider>:<family>`, spent by its models. None where it counted no window, or names no
/// model of the provider.
fn bucket(provider: &str, group: QuotaGroup) -> Option<Bucket> {
    if group.windows.is_empty() {
        return None;
    }
    let (name, models) = if group.group == provider {
        (format!("{provider}:shared"), BucketModels::All)
    } else {
        let ids = group
            .models
            .iter()
            .filter_map(|model| vendor_model(provider, model))
            .collect();
        (group.group, steery_driver_common::capacity::spent_by(ids)?)
    };
    let windows = group
        .windows
        .into_iter()
        .map(steery_driver_common::capacity::window)
        .collect();
    Some(steery_driver_common::capacity::bucket(name, models, windows))
}

/// What `omp usage --json` printed; none for pi, which has no such command.
async fn usage(harness: Harness, binary: &Path) -> Result<Option<Value>, Error> {
    if harness != Harness::Omp {
        return Ok(None);
    }
    let probe_dir = models::Private::new()
        .map_err(|why| steery_driver_common::outcome::unclassified(format!("omp usage {why}")))?;
    let mut command = helper(binary);
    command.current_dir(&probe_dir.0).args(["usage", "--json"]);
    let answer = ask_within(command, WITHIN)
        .await
        .map_err(|why| steery_driver_common::outcome::unclassified(format!("omp usage {why}")))?;
    if answer.code != Some(0) {
        return Err(steery_driver_common::outcome::failed(format!(
            "omp usage exited with {}: {}",
            answer
                .code
                .map_or("a signal".to_owned(), |code| code.to_string()),
            answer.said
        )));
    }
    serde_json::from_slice(&answer.stdout)
        .map(Some)
        .map_err(|why| {
            steery_driver_common::outcome::unclassified(format!("omp usage printed no JSON: {why}"))
        })
}

/// The groups that `usage` (omp's report, none for pi), the models `listed` and the refusal
/// that `standing` make: one for each account that the report names, one for each provider
/// that `listed` names and the report does not, and the refusal on top.
fn groups(usage: Option<&Value>, listed: &[Model], standing: Option<Limit>) -> Vec<QuotaGroup> {
    let mut groups = Vec::new();
    if let Some(usage) = usage {
        from_usage(usage, listed, &mut groups);
    }
    for provider in providers(listed) {
        if !groups.iter().any(|group| group.group == provider) {
            add(
                &mut groups,
                group(
                    provider,
                    models_of(provider, listed, None),
                    None,
                    Vec::new(),
                ),
            );
        }
    }
    if let Some(limit) = standing {
        refused(&mut groups, listed, &limit);
    }
    groups
}

/// The providers of `listed`, each once, in order.
fn providers(listed: &[Model]) -> Vec<&str> {
    let mut named: Vec<&str> = Vec::new();
    for provider in listed.iter().filter_map(|model| model.provider.as_deref()) {
        if !named.contains(&provider) {
            named.push(provider);
        }
    }
    named
}

/// The ids of `listed` that `provider` serves, and where `tier` is given, that name it.
fn models_of(provider: &str, listed: &[Model], tier: Option<&str>) -> Vec<String> {
    let tier = tier.map(str::to_lowercase);
    listed
        .iter()
        .filter(|model| model.provider.as_deref() == Some(provider))
        .filter(|model| {
            tier.as_ref()
                .is_none_or(|tier| model.model.to_lowercase().contains(tier))
        })
        .map(|model| model.model.clone())
        .collect()
}

/// A group whose state and `retry_at` are what its `windows` make.
fn group(
    name: &str,
    models: Vec<String>,
    account: Option<String>,
    windows: Vec<QuotaWindow>,
) -> QuotaGroup {
    let state = quota::state(&windows);
    let retry_at = (state == QuotaState::Exhausted)
        .then(|| quota::resets(&windows))
        .flatten();
    QuotaGroup {
        group: name.to_owned(),
        models,
        account,
        state,
        windows,
        retry_at,
    }
}

/// Adds `group` unless the same account is in its group already.
fn add(groups: &mut Vec<QuotaGroup>, group: QuotaGroup) {
    if !groups
        .iter()
        .any(|kept| kept.group == group.group && kept.account == group.account)
    {
        groups.push(group);
    }
}

/// The groups of omp's report: its usage reports, then the credentials that have no usage
/// endpoint, then the logins that are signed out.
fn from_usage(usage: &Value, listed: &[Model], groups: &mut Vec<QuotaGroup>) {
    let rows = |key: &str| -> Vec<&Value> {
        usage
            .get(key)
            .and_then(Value::as_array)
            .map(|rows| rows.iter().collect())
            .unwrap_or_default()
    };
    for report in rows("reports") {
        for counted in from_report(report, listed) {
            add(groups, counted);
        }
    }
    for (key, signed_out) in [
        ("accountsWithoutUsage", false),
        ("disabledCredentials", true),
    ] {
        for credential in rows(key) {
            let Some(provider) = credential.get("provider").and_then(Value::as_str) else {
                continue;
            };
            let account = account_of(Some(credential), &[]);
            let mut said = group(
                provider,
                models_of(provider, listed, None),
                account,
                Vec::new(),
            );
            if signed_out {
                said.state = QuotaState::SignedOut;
            }
            add(groups, said);
        }
    }
}

/// The groups of one usage report: the account's own windows, and one more for each model
/// family that the provider counts apart (`scope.tier`, `scope.modelId`), which spends it
/// only.
pub(crate) fn from_report(report: &Value, listed: &[Model]) -> Vec<QuotaGroup> {
    let Some(provider) = report.get("provider").and_then(Value::as_str) else {
        return Vec::new();
    };
    let limits: Vec<&Value> = report
        .get("limits")
        .and_then(Value::as_array)
        .map(|limits| limits.iter().collect())
        .unwrap_or_default();
    let scopes: Vec<&Value> = limits
        .iter()
        .filter_map(|limit| limit.get("scope"))
        .collect();
    let account = account_of(report.get("metadata"), &scopes);
    let tier = |limit: &Value| -> Option<String> {
        let scope = limit.get("scope")?;
        if scope.get("shared").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        ["tier", "modelId"]
            .iter()
            .find_map(|key| scope.get(key)?.as_str())
            .map(str::to_owned)
    };
    let windows_of = |wanted: Option<&str>| -> Vec<QuotaWindow> {
        let mut windows: Vec<QuotaWindow> = Vec::new();
        for window in limits
            .iter()
            .filter(|limit| tier(limit).as_deref() == wanted)
            .filter_map(|limit| counted(limit))
        {
            // Several limits of one span count the same allowance: the least left is true.
            match windows.iter_mut().find(|kept| kept.id == window.id) {
                Some(kept) if window.left_pct < kept.left_pct => *kept = window,
                Some(_) => {}
                None => windows.push(window),
            }
        }
        windows
    };
    let mut groups = vec![group(
        provider,
        models_of(provider, listed, None),
        account.clone(),
        windows_of(None),
    )];
    let mut tiers: Vec<String> = Vec::new();
    for named in limits.iter().filter_map(|limit| tier(limit)) {
        if !tiers.contains(&named) {
            tiers.push(named);
        }
    }
    for named in tiers {
        let models = models_of(provider, listed, Some(&named));
        // A family that no listed model names spends nothing that a person can pick.
        if !models.is_empty() {
            groups.push(group(
                &format!("{provider}:{}", named.to_lowercase()),
                models,
                account.clone(),
                windows_of(Some(&named)),
            ));
        }
    }
    groups
}

/// The id of the account that `row` (a report's `metadata`, or a credential) and the `scopes`
/// of its limits name, hashed: the organization's, else the account's.
fn account_of(row: Option<&Value>, scopes: &[&Value]) -> Option<String> {
    let ids = ids_of(row, scopes);
    quota::account(&ids.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>())
}

/// The ids that `row` and `scopes` name, most specific first: each organization's, then each
/// account's, with what each names.
fn ids_of(row: Option<&Value>, scopes: &[&Value]) -> Vec<(String, AccountKind)> {
    let said = |key: &str, kind: AccountKind| -> Vec<(String, AccountKind)> {
        row.into_iter()
            .chain(scopes.iter().copied())
            .filter_map(|from| Some((from.get(key)?.as_str()?.to_owned(), kind)))
            .collect()
    };
    let mut ids = said("orgId", AccountKind::Org);
    ids.extend(said("accountId", AccountKind::Seat));
    ids
}

/// One limit as a window: none where it is not counted over a span of time, or says no count.
fn counted(limit: &Value) -> Option<QuotaWindow> {
    let window = limit.get("window")?;
    let used = used(
        limit.get("amount")?,
        limit.get("status").and_then(Value::as_str),
    )?;
    quota::window(
        span(window)?,
        1.0 - used,
        window.get("resetsAt").and_then(Value::as_u64),
    )
}

/// The part of an allowance that is used, as omp reads an amount: its fraction, else what is
/// used of its limit, else a percent used, else what is left; else all of it where the limit
/// says it is `exhausted`.
fn used(amount: &Value, status: Option<&str>) -> Option<f64> {
    let number = |key: &str| amount.get(key).and_then(Value::as_f64);
    if let Some(used) = number("usedFraction") {
        return Some(used);
    }
    if let (Some(used), Some(limit)) = (number("used"), number("limit"))
        && limit > 0.0
    {
        return Some(used / limit);
    }
    if amount.get("unit").and_then(Value::as_str) == Some("percent")
        && let Some(used) = number("used")
    {
        return Some(used / 100.0);
    }
    if let Some(left) = number("remainingFraction") {
        return Some(1.0 - left);
    }
    (status == Some("exhausted")).then_some(1.0)
}

/// A window's name: `5h` and `weekly` where its length is that, else what omp calls it.
fn span(window: &Value) -> Option<String> {
    match window.get("durationMs").and_then(Value::as_u64) {
        Some(length) if length == 5 * HOUR => return Some("5h".into()),
        Some(length) if length == 24 * HOUR => return Some("daily".into()),
        Some(length) if length == 7 * 24 * HOUR => return Some("weekly".into()),
        Some(length) if length == 30 * 24 * HOUR => return Some("monthly".into()),
        _ => {}
    }
    window
        .get("id")
        .or_else(|| window.get("label"))?
        .as_str()
        .map(str::to_owned)
}

/// Lays a refusal for quota that has not lifted on the group of its provider, where the
/// provider has one account. With several, the refusal does not say which account it was.
fn refused(groups: &mut Vec<QuotaGroup>, listed: &[Model], limit: &Limit) {
    let provider = limit.provider.clone().or_else(|| {
        let named = limit.model.as_deref()?;
        listed
            .iter()
            .find(|model| {
                model.model == named
                    || model
                        .model
                        .rsplit_once('/')
                        .is_some_and(|(_, id)| id == named)
            })?
            .provider
            .clone()
    });
    let Some(provider) = provider else {
        return;
    };
    let mine: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| group.group == provider && group.state != QuotaState::SignedOut)
        .map(|(at, _)| at)
        .collect();
    match mine.as_slice() {
        [only] => {
            let group = &mut groups[*only];
            group.state = QuotaState::Exhausted;
            group.retry_at = Some(
                group
                    .retry_at
                    .map_or(limit.retry_at, |at| at.max(limit.retry_at)),
            );
        }
        [] if !groups.iter().any(|group| group.group == provider) => {
            let mut group = group(
                &provider,
                models_of(&provider, listed, None),
                None,
                Vec::new(),
            );
            group.state = QuotaState::Exhausted;
            group.retry_at = Some(limit.retry_at);
            groups.push(group);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(provider: &str, id: &str) -> Model {
        Model {
            provider: Some(provider.into()),
            model: format!("{provider}/{id}"),
            label: None,
            thinking: Vec::new(),
            cost: None,
            runs: Vec::new(),
            access: None,
        }
    }

    fn listed() -> Vec<Model> {
        vec![
            model("anthropic", "claude-sonnet-5"),
            model("anthropic", "claude-opus-5"),
            model("openai-codex", "gpt-6"),
            model("google", "gemini-4"),
        ]
    }

    /// A limit as omp's Claude usage provider builds it (`packages/ai/src/usage/claude.ts`).
    fn limit(id: &str, window: &str, hours: u64, used: f64, resets: u64, scope: Value) -> Value {
        let mut scope = scope;
        scope["provider"] = "anthropic".into();
        json!({
            "id": id, "label": id, "scope": scope,
            "window": {"id": window, "label": window, "durationMs": hours * HOUR, "resetsAt": resets},
            "amount": {"used": used * 100.0, "limit": 100, "remaining": (1.0 - used) * 100.0,
                       "usedFraction": used, "remainingFraction": 1.0 - used, "unit": "percent"},
            "status": if used >= 1.0 { "exhausted" } else { "ok" }
        })
    }

    fn windows(group: &QuotaGroup) -> Vec<(&str, u8, Option<u64>)> {
        group
            .windows
            .iter()
            .map(|w| (w.id.as_str(), w.left_pct, w.resets_at))
            .collect()
    }

    fn by_name<'a>(groups: &'a [QuotaGroup], name: &str) -> Vec<&'a QuotaGroup> {
        groups.iter().filter(|group| group.group == name).collect()
    }

    #[test]
    fn a_report_is_the_windows_it_counts_and_a_family_it_counts_apart() {
        // Extra usage is a spend: no window, so no count of the plan.
        let mut extra = limit(
            "anthropic:extra",
            "extra",
            1,
            1.0,
            1,
            json!({"windowId": "extra"}),
        );
        extra.as_object_mut().unwrap().remove("window");
        let usage = json!({
            "generatedAt": 1, "capacity": {}, "accountsWithoutUsage": [], "disabledCredentials": [],
            "reports": [{
                "provider": "anthropic", "fetchedAt": 1,
                "metadata": {"accountId": "acct-1", "orgId": "org-1", "email": "person@example.com"},
                "limits": [
                    limit("anthropic:5h", "5h", 5, 0.42, 1_000, json!({"windowId": "5h", "shared": true})),
                    limit("anthropic:7d", "7d", 168, 0.81, 2_000, json!({"windowId": "7d", "shared": true})),
                    limit("anthropic:7d:opus", "7d", 168, 1.0, 3_000, json!({"windowId": "7d", "tier": "opus"})),
                    extra,
                ]
            }]
        });
        let groups = groups(Some(&usage), &listed(), None);
        let anthropic = by_name(&groups, "anthropic");
        assert_eq!(anthropic.len(), 1);
        let anthropic = anthropic[0];
        assert_eq!(
            windows(anthropic),
            [("5h", 58, Some(1_000)), ("weekly", 19, Some(2_000))]
        );
        assert_eq!(anthropic.state, QuotaState::Low);
        assert_eq!(
            anthropic.models,
            ["anthropic/claude-sonnet-5", "anthropic/claude-opus-5"]
        );
        // `printf 'steery-quota:org-1' | shasum -a 256`: the organization, as Claude Code's.
        assert_eq!(
            anthropic.account.as_deref(),
            Some("da7d7801088580cdca306080f2c23930c6cc3ab50acbd5c762efb6c89db55ab4")
        );
        // The Opus week is used up: only Opus is, and the account is not.
        let opus = by_name(&groups, "anthropic:opus");
        assert_eq!(opus.len(), 1);
        assert_eq!(opus[0].state, QuotaState::Exhausted);
        assert_eq!(opus[0].retry_at, Some(3_000));
        assert_eq!(opus[0].models, ["anthropic/claude-opus-5"]);
        assert_eq!(opus[0].account, anthropic.account);
        // Every other listed provider has a group that says nothing but that it is there.
        for provider in ["openai-codex", "google"] {
            let other = by_name(&groups, provider);
            assert_eq!(other[0].state, QuotaState::Available);
            assert!(other[0].windows.is_empty() && other[0].account.is_none());
        }
        // The person's email is nowhere in what the driver says.
        let said = serde_json::to_string(&groups).unwrap();
        for secret in ["person@example.com", "org-1", "acct-1"] {
            assert!(!said.contains(secret), "{said}");
        }
    }

    #[test]
    fn a_window_that_is_used_up_makes_the_group_exhausted_until_the_last_one_resets() {
        let usage = json!({"reports": [{
        "provider": "anthropic", "limits": [
            limit("a", "5h", 5, 1.0, 1_000, json!({"shared": true})),
            limit("b", "7d", 168, 1.0, 9_000, json!({"shared": true})),
        ]}]});
        let groups = groups(Some(&usage), &listed(), None);
        assert_eq!(groups[0].state, QuotaState::Exhausted);
        assert_eq!(groups[0].retry_at, Some(9_000));
        assert_eq!(groups[0].account, None, "no id, no account");
    }

    #[test]
    fn a_login_omp_could_not_refresh_is_signed_out_and_a_credential_with_no_count_is_available() {
        // `omp usage --json` on a Mac whose Anthropic login expired (omp 18.22.2).
        let usage = json!({
            "generatedAt": 1796936742485_u64, "reports": [], "accountsWithoutUsage": [
                {"id": 2, "provider": "openai-codex", "type": "api_key"}
            ],
            "disabledCredentials": [{
                "id": 1, "provider": "anthropic", "type": "oauth",
                "cause": "oauth refresh failed: OAuthError: anthropic token refresh failed: 400",
                "email": "person@example.com", "accountId": "acct-1", "orgId": "org-1",
                "orgName": "Person's Organization", "disabledAtMs": 1795118042000_u64
            }], "capacity": {}
        });
        let groups = groups(Some(&usage), &listed(), None);
        let anthropic = by_name(&groups, "anthropic");
        assert_eq!(anthropic.len(), 1);
        assert_eq!(anthropic[0].state, QuotaState::SignedOut);
        assert!(anthropic[0].account.is_some());
        let codex = by_name(&groups, "openai-codex");
        assert_eq!(codex.len(), 1, "once, though listed too");
        assert_eq!(codex[0].state, QuotaState::Available);
        assert_eq!(codex[0].models, ["openai-codex/gpt-6"]);
        let said = serde_json::to_string(&groups).unwrap();
        for secret in ["person@example.com", "org-1", "acct-1", "Organization"] {
            assert!(!said.contains(secret), "{said}");
        }
    }

    #[test]
    fn pi_has_no_command_so_it_says_available_for_each_provider_it_lists() {
        let groups = groups(None, &listed(), None);
        let names: Vec<&str> = groups.iter().map(|group| group.group.as_str()).collect();
        assert_eq!(names, ["anthropic", "openai-codex", "google"]);
        assert!(
            groups
                .iter()
                .all(|group| group.state == QuotaState::Available
                    && group.windows.is_empty()
                    && group.account.is_none()
                    && group.retry_at.is_none())
        );
        assert!(super::groups(None, &[], None).is_empty());
    }

    #[test]
    fn a_refusal_that_has_not_lifted_exhausts_the_one_account_of_its_provider() {
        let refusal = |provider: Option<&str>, model: Option<&str>| Limit {
            retry_at: 5_000,
            provider: provider.map(str::to_owned),
            model: model.map(str::to_owned),
        };
        let groups = groups(None, &listed(), Some(refusal(Some("anthropic"), None)));
        assert_eq!(groups[0].group, "anthropic");
        assert_eq!(groups[0].state, QuotaState::Exhausted);
        assert_eq!(groups[0].retry_at, Some(5_000));
        assert_eq!(groups[1].state, QuotaState::Available);
        // Named by its model alone, as Claude Code and pi name it.
        let by_model = super::groups(None, &listed(), Some(refusal(None, Some("gpt-6"))));
        assert_eq!(by_model[1].state, QuotaState::Exhausted);
        // A provider with no model listed and no report still gets the group.
        let alone = super::groups(None, &[], Some(refusal(Some("kimi"), None)));
        assert_eq!(alone.len(), 1);
        assert_eq!(alone[0].state, QuotaState::Exhausted);
        // Two accounts of a provider: the refusal does not say which one it was.
        let two = json!({"reports": [
            {"provider": "anthropic", "metadata": {"orgId": "org-1"}, "limits": []},
            {"provider": "anthropic", "metadata": {"orgId": "org-2"}, "limits": []}
        ]});
        let ambiguous = super::groups(
            Some(&two),
            &listed(),
            Some(refusal(Some("anthropic"), None)),
        );
        assert_eq!(by_name(&ambiguous, "anthropic").len(), 2);
        assert!(
            by_name(&ambiguous, "anthropic")
                .iter()
                .all(|group| group.state == QuotaState::Available)
        );
        // A signed-out account is not exhausted by it.
        let out = json!({"disabledCredentials": [{"provider": "anthropic", "type": "oauth"}]});
        let signed_out = super::groups(
            Some(&out),
            &listed(),
            Some(refusal(Some("anthropic"), None)),
        );
        assert_eq!(signed_out[0].state, QuotaState::SignedOut);
    }

    #[test]
    fn omp_reads_an_amount_as_its_own_code_does() {
        let amount = |amount: Value, status: Option<&str>| used(&amount, status);
        assert_eq!(
            amount(json!({"usedFraction": 0.25, "unit": "percent"}), None),
            Some(0.25)
        );
        assert_eq!(
            amount(json!({"used": 30, "limit": 120, "unit": "requests"}), None),
            Some(0.25)
        );
        assert_eq!(
            amount(json!({"used": 25, "unit": "percent"}), None),
            Some(0.25)
        );
        assert_eq!(
            amount(json!({"remainingFraction": 0.75, "unit": "percent"}), None),
            Some(0.25)
        );
        assert_eq!(
            amount(json!({"unit": "unknown"}), Some("exhausted")),
            Some(1.0)
        );
        assert_eq!(amount(json!({"unit": "unknown"}), Some("ok")), None);
        assert_eq!(
            amount(json!({"used": 3, "limit": 0, "unit": "usd"}), None),
            None
        );
        let window = |ms: u64| span(&json!({"id": "x", "durationMs": ms}));
        assert_eq!(window(5 * HOUR).as_deref(), Some("5h"));
        assert_eq!(window(24 * HOUR).as_deref(), Some("daily"));
        assert_eq!(window(168 * HOUR).as_deref(), Some("weekly"));
        assert_eq!(window(720 * HOUR).as_deref(), Some("monthly"));
        assert_eq!(window(HOUR).as_deref(), Some("x"));
    }
}
