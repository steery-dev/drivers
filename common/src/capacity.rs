//! `capacity` (protocol 26): the models that a harness runs here and what each of its
//! accounts has left. What the drivers share: the methods a driver declares, the hash of an
//! account, and a bucket whose state rests only on counted windows: with no count it is
//! `unknown`, never `ok`.

use std::collections::BTreeMap;

use steery_sdk::wire::capacity::{
    Account, AccountKind, Bucket, BucketModels, BucketState, Capacity, Identity, Model, Reach,
    SignedIn, Window,
};
use steery_sdk::wire::harness::{self, QuotaWindow};

use crate::quota::LOW_PCT;

/// Each method of `answered`, at the newest version that `steery-sdk` speaks for it.
pub fn methods(answered: &[&str]) -> BTreeMap<String, u32> {
    answered
        .iter()
        .map(|method| ((*method).to_owned(), steery_sdk::method::version(method)))
        .collect()
}

/// A model that `models` of 23 and 24 listed, with its label and its road, its vendor and
/// the vendor's id where the driver knows them, and whether the harness reaches its endpoint
/// ([`crate::reach`]).
pub fn model(
    listed: harness::Model,
    vendor: Option<String>,
    vendor_model: Option<String>,
    reach: Option<Reach>,
) -> Model {
    Model {
        model: listed.model,
        label: listed.label,
        vendor,
        vendor_model,
        levels: listed.thinking,
        runs: listed.runs,
        cost: listed.cost,
        access: listed.access,
        reach,
    }
}

/// `capacity` from what `models` of 23 and 24 says, for a harness whose models one vendor
/// serves and which counts nothing here: each model with `vendor` and the vendor's id that
/// `vendor_model` reads in its harness id, and one identity at `vendor`, signed in as
/// `models` says, on `account` (none: unknown), with no bucket, so its allowance reads
/// `unknown`. Every model goes to one endpoint, which the harness reaches as `reach` says.
pub fn of_models(
    listed: harness::Models,
    vendor: &str,
    vendor_model: impl Fn(&str) -> Option<String>,
    account: Option<Account>,
    reach: Option<Reach>,
) -> Capacity {
    let signed_in = signed_in(listed.signed_in);
    Capacity {
        models: listed
            .models
            .into_iter()
            .map(|listed| {
                let id = vendor_model(&listed.model);
                model(listed, Some(vendor.to_owned()), id, reach.clone())
            })
            .collect(),
        identities: vec![Identity {
            vendor: vendor.to_owned(),
            account,
            signed_in,
            signed_in_at: listed
                .signed_in_at
                .filter(|_| signed_in == SignedIn::Yes),
            buckets: Vec::new(),
        }],
        watch: listed.watch,
    }
}

/// What a probe of the harness said of its sign-in: none is `unknown`.
pub fn signed_in(said: Option<bool>) -> SignedIn {
    match said {
        Some(true) => SignedIn::Yes,
        Some(false) => SignedIn::No,
        None => SignedIn::Unknown,
    }
}

/// The account at `vendor` of the first of `ids` that is the vendor's own id, with what it
/// names. An email is no id: it names a person, and nothing of it leaves, not even hashed.
/// None where no id is one, or `vendor` is no lowercase token.
pub fn account(vendor: &str, ids: &[(&str, AccountKind)]) -> Option<Account> {
    ids.iter()
        .map(|(id, kind)| (id.trim(), *kind))
        .find(|(id, _)| !id.is_empty() && !id.contains('@'))
        .and_then(|(id, kind)| Account::of(vendor, id, kind).ok())
}

/// A window of 23's `quota` as 26 says it.
pub fn window(window: QuotaWindow) -> Window {
    Window {
        id: window.id,
        left_pct: window.left_pct,
        resets_at: window.resets_at,
    }
}

/// The bucket `bucket` (the vendor first: `google:gemini-weekly`) that `models` spend, from
/// what the harness counted, `windows`: `exhausted` where one has nothing left, with when the
/// last of those resets; `low` where the least left is [`LOW_PCT`] or less; `ok` else. With no
/// window, nothing counts it, and it is `unknown`.
pub fn bucket(bucket: String, models: BucketModels, windows: Vec<Window>) -> Bucket {
    let least = windows.iter().map(|window| window.left_pct).min();
    let state = match least {
        None => BucketState::Unknown,
        Some(0) => BucketState::Exhausted,
        Some(least) if least <= LOW_PCT => BucketState::Low,
        Some(_) => BucketState::Ok,
    };
    let retry_at = (state == BucketState::Exhausted)
        .then(|| {
            windows
                .iter()
                .filter(|window| window.left_pct == 0)
                .map(|window| window.resets_at)
                .try_fold(None, |latest: Option<u64>, at| at.map(|at| latest.max(Some(at))))
                .flatten()
        })
        .flatten();
    Bucket {
        bucket,
        models,
        state,
        windows,
        retry_at,
        vendor_said: false,
    }
}

/// The models of a bucket: `vendor_models` where it names some, else none (a bucket must
/// name at least one, or say `all`).
pub fn spent_by(vendor_models: Vec<String>) -> Option<BucketModels> {
    (!vendor_models.is_empty()).then_some(BucketModels::Models(vendor_models))
}

/// The one bucket of `buckets` that the model `vendor_model` spends: the only one that names
/// it (or says `all`), else the only one of those with nothing left. None where no bucket, or
/// more than one, is it.
pub fn bucket_of(buckets: &[Bucket], vendor_model: &str) -> Option<String> {
    let spending: Vec<&Bucket> = buckets
        .iter()
        .filter(|bucket| match &bucket.models {
            BucketModels::All => true,
            BucketModels::Models(models) => models.iter().any(|model| model == vendor_model),
        })
        .collect();
    let one = |of: Vec<&Bucket>| match of.as_slice() {
        [bucket] => Some(bucket.bucket.clone()),
        _ => None,
    };
    one(spending.clone()).or_else(|| {
        one(spending
            .into_iter()
            .filter(|bucket| bucket.state == BucketState::Exhausted)
            .collect())
    })
}
