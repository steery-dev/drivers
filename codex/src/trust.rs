//! Codex's second need (PROTOCOL.md §4.1, Needs): its person's trust in Steery's hooks.
//!
//! Codex runs a hook only after its person trusted the hook's exact content. Until then it
//! runs none of Steery's, and two things stop. A moment of Codex's (a tool call that needs a
//! decision, a request for more permissions) never reaches the person. And a turn Steery
//! starts cannot get more permissions: no person sits at the app server that runs it, so
//! Codex refuses each request at once. On 2026-11-08 every Steery hook on Mark's Mac was
//! untrusted, and each Codex test stopped at its first `git fetch`.
//!
//! The person trusts the hooks on Steery's card. The driver then writes the trust through
//! Codex's own app server (`config/batchWrite`, `hooks.state`), as Codex's `/hooks` review
//! writes it: each Steery hook Codex lists as not run, at the hash Codex lists. Nothing
//! else is trusted, and a hook whose content changes later needs its person again.

use std::path::Path;

use serde_json::{Map, Value, json};
use steery_sdk::wire::harness::{Give, Given, Need, Way};
use steery_sdk::Error;

use crate::appserver::AppServer;

/// The need, by its id in every plan.
pub const NEED: &str = "hooks";
/// Its one way.
const TRUST: &str = "trust";

/// The need, where Codex lists a Steery hook that it does not run.
pub fn need() -> Need {
    Need {
        id: NEED.into(),
        title: "Let Codex run Steery's hooks?".into(),
        line: "Codex runs a hook only after you trust it. Until then, a Codex session cannot \
               ask you for more permissions (for example, to use the network), and Steery \
               does not see when Codex waits for you."
            .into(),
        ways: vec![Way {
            id: TRUST.into(),
            label: "Trust Steery's hooks".into(),
            about: Some(
                "Codex runs Steery's command at each of these moments. If the hooks change, \
                 Codex asks you again."
                    .into(),
            ),
            link: None,
            fields: Vec::new(),
            ends_at: None,
        }],
    }
}

/// `needs/give`: trust each Steery hook that Codex in its home `root` lists as not run.
/// `hook` is the runtime's hook line from the last plan this driver answered. A driver that
/// started since has none, and reads it from the hooks that Codex lists
/// ([`crate::setup::written_hook`]): the person's one answer is enough, and is not asked
/// again after the next plan.
pub async fn give(
    binary: &Path,
    root: &Path,
    hook: Option<&str>,
    give: Give,
) -> Result<Given, Error> {
    if give.way != TRUST {
        return Err(no_way(format!(
            "Codex has no way {} to trust its hooks",
            give.way
        )));
    }
    let listed = crate::setup::listed_hooks(binary, root)
        .await
        .map_err(|why| {
            steery_driver_common::outcome::unclassified(format!("Codex did not list its hooks: {why}"))
        })?;
    let hook = match hook {
        Some(hook) => hook.to_owned(),
        None => crate::setup::written_hook(&listed)
            .map_err(|why| {
                steery_driver_common::outcome::unclassified(format!("{why}. Ask again after the next plan."))
            })?
            .ok_or_else(|| steery_driver_common::outcome::unclassified("Codex lists no hook of Steery's here"))?,
    };
    let hooks = crate::setup::steery_hooks_in(&listed, root, &hook).map_err(|why| {
        steery_driver_common::outcome::unclassified(format!("Codex did not list its hooks: {why}"))
    })?;
    if hooks.untrusted.is_empty() {
        return Err(steery_driver_common::outcome::unclassified("Codex runs every Steery hook already"));
    }
    let state: Map<String, Value> = hooks
        .untrusted
        .iter()
        .map(|(key, hash)| (key.clone(), json!({"trusted_hash": hash})))
        .collect();
    let mut command = steery_driver_common::program::helper(binary);
    command.env("CODEX_HOME", root);
    let mut server = AppServer::open(command, false)
        .await
        .map_err(|e| steery_driver_common::outcome::unclassified(e.to_string()))?;
    let written = server
        .call(
            "config/batchWrite",
            json!({
                "edits": [{"keyPath": "hooks.state", "value": state, "mergeStrategy": "upsert"}],
                "reloadUserConfig": true,
            }),
        )
        .await;
    server.close().await;
    written.map_err(|e| {
        steery_driver_common::outcome::unclassified(format!("Codex did not keep the trust: {e}"))
    })?;
    Ok(Given::Done {
        line: format!(
            "Codex runs Steery's {} hooks on this host",
            hooks.untrusted.len()
        ),
        env: Default::default(),
        unset: Vec::new(),
    })
}

/// A need or way that the harness does not offer here: the person picked what it cannot do.
fn no_way(line: impl Into<String>) -> Error {
    Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, line)
}
