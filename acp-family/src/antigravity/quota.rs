//! `quota` (protocol 22): what Antigravity's account has left, as `agy usage --json` says it.
//!
//! Antigravity counts a 5-hour and a weekly limit for each group of models. Its output is
//! `{"command": {"data": {"groups": [{"name", "description", "buckets": [{"id", "window",
//! "remaining_fraction", "reset_time"?, "disabled"?}]}]}}}`. A bucket's `id` is the group's
//! short name and its window (`gemini-weekly`, `3p-5h`). A `disabled` bucket does not apply
//! now: with the weekly limit used up, "the 5-hour limit does not currently apply". Each
//! group's `description` ends in a line that names its models by label (`Models within this
//! group: Gemini 4 Neon, …`), which `models` also lists, each as a model and its id.
//!
//! The command names no account, so no group has one. Signed out it prints nothing and exits
//! 1, its standard error saying `Please sign in to view account usage.`

use std::path::Path;

use chrono::DateTime;
use serde_json::Value;
use steery_driver_common::program::{ask_within, helper};
use steery_driver_common::quota::{self, WITHIN};
use steery_sdk::Error;
use steery_sdk::wire::capacity::Bucket;
use steery_sdk::wire::harness::{Model, Quota, QuotaGroup, QuotaState, QuotaWindow};

/// What `agy usage` says on standard error where Antigravity is not signed in.
const SIGNED_OUT: &str = "Please sign in";

/// What a group's description says before the labels of its models.
const MODELS: &str = "Models within this group:";

/// The group of an Antigravity that is not signed in: its output names none.
const GROUP: &str = "antigravity";

/// `quota` for Antigravity in the person's home `home`: `no-binary` where `agy` is not here,
/// refused with why where `agy usage` gave neither a count nor a sign-in answer. `listed` is
/// what `models` lists, to name each group's models by their ids.
pub async fn read(home: &Path, listed: &[Model]) -> Result<Quota, Error> {
    let Some(stdout) = usage(home).await? else {
        return Ok(Quota {
            groups: vec![QuotaGroup {
                group: GROUP.into(),
                models: Vec::new(),
                account: None,
                state: QuotaState::SignedOut,
                windows: Vec::new(),
                retry_at: None,
            }],
        });
    };
    groups(&stdout, listed)
}

/// The buckets of `capacity` (protocol 26): each bucket of `agy usage --json` that applies
/// now, as `google:<its id>` (`google:gemini-weekly`), with its one counted window, spent by
/// the models of its group that `listed` names. None where Antigravity is not signed in.
pub async fn buckets(home: &Path, listed: &[Model]) -> Result<Option<Vec<Bucket>>, Error> {
    let Some(stdout) = usage(home).await? else {
        return Ok(None);
    };
    Ok(Some(
        named(&stdout)?
            .iter()
            .flat_map(|group| {
                let models: Vec<String> = group
                    .get("description")
                    .and_then(Value::as_str)
                    .map(|said| models(said, listed))
                    .unwrap_or_default();
                group
                    .get("buckets")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(move |bucket| {
                        let id = bucket.get("id")?.as_str()?;
                        let counted = window(bucket)?;
                        Some(steery_driver_common::capacity::bucket(
                            format!("google:{id}"),
                            steery_driver_common::capacity::spent_by(models.clone())?,
                            vec![steery_driver_common::capacity::window(counted)],
                        ))
                    })
            })
            .collect(),
    ))
}

/// What `agy usage --json` printed, from `home`; none where Antigravity is not signed in.
/// `no-binary` where `agy` is not here, refused with why where it said neither.
async fn usage(home: &Path) -> Result<Option<Vec<u8>>, Error> {
    let binary = super::binary(home)
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "agy is not installed here"))?;
    let probe = super::ProbeHome::new(home)
        .map_err(steery_driver_common::outcome::unclassified)?;
    let mut command = helper(&binary);
    command
        .args(["usage", "--json"])
        .env("HOME", probe.home())
        .current_dir(probe.cwd());
    let answer = ask_within(command, WITHIN)
        .await
        .map_err(|why| steery_driver_common::outcome::unclassified(format!("agy usage {why}")))?;
    if answer.code == Some(0) {
        return Ok(Some(answer.stdout));
    }
    if answer.said.contains(SIGNED_OUT) {
        return Ok(None);
    }
    Err(steery_driver_common::outcome::failed(format!(
        "agy usage exited with {}: {}",
        answer
            .code
            .map_or("a signal".to_owned(), |code| code.to_string()),
        answer.said
    )))
}

/// The groups that the output `stdout` of `agy usage --json` names.
fn groups(stdout: &[u8], listed: &[Model]) -> Result<Quota, Error> {
    Ok(Quota {
        groups: named(stdout)?
            .iter()
            .filter_map(|group| one(group, listed))
            .collect(),
    })
}

/// The groups of the output `stdout` of `agy usage --json`, as it printed them.
fn named(stdout: &[u8]) -> Result<Vec<Value>, Error> {
    let report: Value = serde_json::from_slice(stdout).map_err(|why| {
        steery_driver_common::outcome::unclassified(format!("agy usage printed no JSON: {why}"))
    })?;
    report
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| steery_driver_common::outcome::unclassified("agy usage named no groups"))
}

/// One group of the output: none where it has no bucket that names it.
fn one(group: &Value, listed: &[Model]) -> Option<QuotaGroup> {
    let buckets = group.get("buckets")?.as_array()?;
    let name = buckets
        .iter()
        .find_map(|bucket| bucket.get("id")?.as_str()?.rsplit_once('-'))
        .map(|(name, _)| name.to_owned())
        .or_else(|| slug(group.get("name")?.as_str()?))?;
    let windows: Vec<QuotaWindow> = buckets.iter().filter_map(window).collect();
    let state = quota::state(&windows);
    let retry_at = (state == QuotaState::Exhausted)
        .then(|| quota::resets(&windows))
        .flatten();
    Some(QuotaGroup {
        group: name,
        models: group
            .get("description")
            .and_then(Value::as_str)
            .map(|said| models(said, listed))
            .unwrap_or_default(),
        account: None,
        state,
        windows,
        retry_at,
    })
}

/// One bucket as a window: none where it does not apply now, or says no count.
fn window(bucket: &Value) -> Option<QuotaWindow> {
    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = bucket.get("window").and_then(Value::as_str).or_else(|| {
        bucket
            .get("id")?
            .as_str()?
            .rsplit_once('-')
            .map(|(_, window)| window)
    })?;
    let resets_at = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
        .and_then(|time| u64::try_from(time.timestamp_millis()).ok());
    quota::window(id, bucket.get("remaining_fraction")?.as_f64()?, resets_at)
}

/// The ids, in `listed`, of the models that a group's `description` names by label.
fn models(description: &str, listed: &[Model]) -> Vec<String> {
    let Some(labels) = description
        .lines()
        .find_map(|line| line.trim().strip_prefix(MODELS))
    else {
        return Vec::new();
    };
    labels
        .split(',')
        .map(str::trim)
        .filter_map(|label| {
            listed
                .iter()
                .find(|model| {
                    model
                        .label
                        .as_deref()
                        .is_some_and(|named| named.eq_ignore_ascii_case(label))
                })
                .map(|model| model.model.clone())
        })
        .collect()
}

/// A name as a short word: `Gemini Models` is `gemini-models`.
fn slug(name: &str) -> Option<String> {
    let slug = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    (!slug.is_empty()).then_some(slug)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model(id: &str, label: &str) -> Model {
        Model {
            provider: None,
            model: id.into(),
            label: Some(label.into()),
            thinking: Vec::new(),
            cost: None,
            runs: Vec::new(),
            access: None,
        }
    }

    /// The models `agy acp` listed on a Mac (Antigravity 1.5.28), by id and label.
    fn listed() -> Vec<Model> {
        vec![
            model("gemini-4-neon", "Gemini 4 Neon"),
            model("gemini-4-carbon", "Gemini 4 Carbon"),
            model("gemini-4-hydrogen", "Gemini 4 Hydrogen"),
            model("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"),
            model("gemini-pro-orchestrator", "Orchestrator (Carbon)"),
            model("gemini-pro-orchestrator-argon", "Orchestrator (Argon)"),
            model("claude-opus-5-5", "Claude Opus 5.5"),
            model("claude-sonnet-5-5", "Claude Sonnet 5.5"),
        ]
    }

    /// What `agy usage --json` printed on 2026-12-10 (Antigravity 1.5.28): the weekly Gemini
    /// limit used up, so its 5-hour limit disabled.
    fn printed() -> Vec<u8> {
        json!({
            "conversation_id": "",
            "status": "SUCCESS",
            "response": "…",
            "duration_seconds": 0,
            "num_turns": 0,
            "usage": {"input_tokens": 0, "output_tokens": 0, "thinking_tokens": 0,
                      "cache_read_tokens": 0, "total_tokens": 0},
            "command": {"name": "usage", "data": {
                "description": "Within each group, models share a weekly limit and a 5-hour limit.",
                "groups": [
                    {
                        "name": "Gemini Models",
                        "description": "Models within this group: Gemini 4 Neon, Gemini 4 Carbon, Gemini 4 Hydrogen, Orchestrator (Neon), Orchestrator (Carbon), Orchestrator (Argon)",
                        "buckets": [
                            {"id": "gemini-weekly", "name": "Weekly Limit Remaining",
                             "description": "You have hit your weekly limit.", "window": "weekly",
                             "remaining_fraction": 0, "reset_time": "2026-12-16T10:01:38Z"},
                            {"id": "gemini-5h", "name": "Five Hour Limit Remaining",
                             "description": "the 5-hour limit does not currently apply.",
                             "window": "5h", "disabled": true,
                             "remaining_fraction": 0.964760422706604}
                        ]
                    },
                    {
                        "name": "Claude and GPT models",
                        "description": "Models within this group: Claude Opus 5.5, Claude Sonnet 5.5",
                        "buckets": [
                            {"id": "3p-weekly", "name": "Weekly Limit Remaining",
                             "window": "weekly", "remaining_fraction": 0.7989359498023987,
                             "reset_time": "2026-12-16T19:06:35Z"},
                            {"id": "3p-5h", "name": "Five Hour Limit Remaining", "window": "5h",
                             "remaining_fraction": 0.9969801306724548,
                             "reset_time": "2026-12-11T02:00:46Z"}
                        ]
                    }
                ]
            }}
        })
        .to_string()
        .into_bytes()
    }

    fn window_of(id: &str, left_pct: u8, resets_at: Option<u64>) -> QuotaWindow {
        QuotaWindow {
            id: id.into(),
            left_pct,
            resets_at,
        }
    }

    #[test]
    fn a_group_is_its_models_and_the_windows_that_apply() {
        let quota = groups(&printed(), &listed()).unwrap();
        assert_eq!(
            quota,
            Quota {
                groups: vec![
                    QuotaGroup {
                        group: "gemini".into(),
                        models: [
                            "gemini-4-neon",
                            "gemini-4-carbon",
                            "gemini-4-hydrogen",
                            "gemini-pro-orchestrator-neon",
                            "gemini-pro-orchestrator",
                            "gemini-pro-orchestrator-argon",
                        ]
                        .map(String::from)
                        .to_vec(),
                        account: None,
                        state: QuotaState::Exhausted,
                        // The disabled 5-hour bucket is no window.
                        windows: vec![window_of("weekly", 0, Some(1_797_415_298_000))],
                        retry_at: Some(1_797_415_298_000),
                    },
                    QuotaGroup {
                        group: "3p".into(),
                        models: ["claude-opus-5-5", "claude-sonnet-5-5"]
                            .map(String::from)
                            .to_vec(),
                        account: None,
                        state: QuotaState::Available,
                        windows: vec![
                            window_of("weekly", 80, Some(1_797_447_995_000)),
                            window_of("5h", 100, Some(1_796_954_446_000)),
                        ],
                        retry_at: None,
                    },
                ]
            }
        );
    }

    #[test]
    fn the_least_left_makes_a_group_low_and_a_model_that_is_not_listed_is_left_out() {
        let printed = json!({"command": {"data": {"groups": [{
            "name": "Gemini Models",
            "description": "Models within this group: Gemini 4 Neon, Gemini 9 Unknown",
            "buckets": [
                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.15},
                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.6}
            ]
        }]}}})
        .to_string();
        let quota = groups(printed.as_bytes(), &listed()).unwrap();
        let group = &quota.groups[0];
        assert_eq!(group.state, QuotaState::Low);
        assert_eq!(group.retry_at, None);
        assert_eq!(group.models, ["gemini-4-neon"]);
        assert_eq!(group.windows[0], window_of("5h", 15, None));
    }

    #[test]
    fn a_name_stands_for_a_group_that_has_no_bucket_id_to_name_it() {
        let printed = json!({"command": {"data": {"groups": [
            {"name": "Gemini Models", "buckets": []},
            {"description": "no name", "buckets": []}
        ]}}})
        .to_string();
        let quota = groups(printed.as_bytes(), &[]).unwrap();
        assert_eq!(quota.groups.len(), 1);
        assert_eq!(quota.groups[0].group, "gemini-models");
        assert_eq!(quota.groups[0].state, QuotaState::Available);
        assert!(quota.groups[0].windows.is_empty());
    }

    #[test]
    fn output_that_names_no_groups_is_refused() {
        for printed in ["", "not json", r#"{"command":{"data":{}}}"#] {
            assert!(
                matches!(groups(printed.as_bytes(), &[]), Err(Error::Refused { .. })),
                "{printed}"
            );
        }
    }
}
