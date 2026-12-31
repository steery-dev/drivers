//! `models`: Antigravity's models, each once with the thinking levels it takes, and whether
//! Antigravity is signed in.
//!
//! `agy models` prints a model once for each level (`gemini-4-neon-high  Gemini 4 Neon
//! (High)`), so it names no model a person picks and then a level of. `agy acp` does: its
//! session's `model` option lists `gemini-4-neon`, and its `thought_level` option the levels
//! the model picked takes (Antigravity 1.5.21: Neon `low` to `xhigh`, Carbon `low` to `high`,
//! the Orchestrators none), which is how a turn sets them ([`crate::listing`]).
//!
//! Whether it is signed in is still `agy models`'s to say: signed out it prints nothing and
//! exits 1, its standard error ending `Error: Please sign in to view available models.`; with
//! `modelProvider` `gemini` in its settings and no `GEMINI_API_KEY`, it says that the variable
//! is not set. A Google sign-in lives in the system keyring, which no driver reads.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use steery_driver_common::program::helper;
use steery_driver_common::quota::WITHIN;
use steery_sdk::wire::harness::{Access, Model, Models};
use steery_sdk::Error;

use crate::listing;

/// Relative path under Steery's config folder where the last listed models are kept so
/// short-lived hook processes resolve `modelName` without running `agy models` or `agy acp`.
const CACHE_FILE: &str = "antigravity/models.json";

fn cache_path(steery_config: &Path) -> PathBuf {
    steery_config.join(CACHE_FILE)
}

/// The models the long-lived driver last saved under `steery_config`, or none when absent
/// or unreadable.
pub(super) fn load_cached(steery_config: &Path) -> Vec<Model> {
    let Ok(bytes) = std::fs::read(cache_path(steery_config)) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

/// Best-effort atomic save of `models` under `steery_config` for short-lived hook processes.
pub(super) fn save_cached(steery_config: &Path, models: &[Model]) {
    if models.is_empty() {
        return;
    }
    let path = cache_path(steery_config);
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(models) else {
        return;
    };
    let tmp = parent.join(format!("models.json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The endpoint Antigravity's turns go to, as its settings (`<root>/settings.json`) say
/// (Antigravity's own changelog): with `modelProvider` `gemini`, a `GEMINI_API_KEY` to
/// `GOOGLE_GEMINI_BASE_URL`, else the Gemini API; else its own sign-in to Google's Code
/// Assist service. None with application default credentials (`AGY_ADC_AUTH`), whose
/// address the driver does not know, and where the settings are there but unreadable.
pub(super) fn endpoint(root: &Path) -> Option<steery_driver_common::access::Endpoint> {
    use steery_driver_common::access::{CODE_ASSIST, GEMINI_API, endpoint};
    let provider = match std::fs::read(root.join("settings.json")) {
        Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()?
            .get("modelProvider")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.trim().is_empty());
    match provider.as_deref() {
        Some("gemini") => endpoint(&var("GOOGLE_GEMINI_BASE_URL").unwrap_or_else(|| GEMINI_API.to_owned())),
        _ if var("AGY_ADC_AUTH").is_some() => None,
        _ => endpoint(CODE_ASSIST),
    }
}

/// What `agy models` says where there is no sign-in, and where the key its settings ask for
/// is not in the environment.
const SIGNED_OUT: [&str; 2] = ["Please sign in", "environment variable is not set"];

/// `models` for Antigravity in the person's home `home`: `no-binary` where `agy` is not
/// here, refused with why where `agy models` gave no list and no sign-in answer, or `agy acp`
/// listed nothing. Antigravity is Google's service: the maker's own road for a model Google
/// made, another company's for the rest (Claude, GPT-OSS).
pub async fn list(home: &Path, root: &Path) -> Result<Models, Error> {
    let binary = super::binary(home)
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "agy is not installed here"))?;
    let watch = vec![root.join("settings.json")];
    let probe = super::ProbeHome::new(home)
        .map_err(steery_driver_common::outcome::unclassified)?;
    if !signed_in(&binary, &probe)
        .await
        .map_err(steery_driver_common::outcome::failed)?
    {
        return Ok(Models {
            models: Vec::new(),
            unlisted: None,
            watch,
            signed_in: Some(false),
            signed_in_at: None,
        });
    }
    let gemini_dir = probe.gemini_dir();
    let acp_args = [
        OsStr::new("--gemini-dir"),
        gemini_dir.as_os_str(),
        OsStr::new("--include-default-customizations=false"),
    ];
    let opened = listing::open(&listing::Server {
        named: "`agy acp`",
        binary: &binary,
        args: &acp_args,
        env: &[("HOME", probe.home().as_os_str())],
        thinking: super::drive::THINKING,
        end: "session/close",
    })
    .await?;
    if let Some(error) = opened.answer.get("error") {
        let said = error["message"].as_str().unwrap_or("refused");
        return Err(steery_driver_common::outcome::failed(format!("`agy acp` opened no session: {said}")));
    }
    let mut models = opened.models(super::drive::THINKING);
    for model in &mut models {
        model.access = Some(
            match steery_driver_common::access::google_made(&model.model) {
                true => Access::Maker,
                false => Access::ThirdParty,
            },
        );
    }
    if models.is_empty() {
        return Err(steery_driver_common::outcome::unclassified("`agy acp` listed no models"));
    }
    Ok(Models {
        models,
        unlisted: None,
        watch,
        signed_in: Some(true),
        signed_in_at: None,
    })
}

/// The listed model and level that Antigravity's own name of a model at a level stands for
/// (`gemini-4-neon-high`: `gemini-4-neon`, `high`), as a window's state names what it runs. A
/// name that no listed model, or model and level, makes is said as it stands.
pub(super) fn run_of(listed: &[Model], named: &str) -> (String, Option<String>) {
    if listed.iter().any(|model| model.model == named) {
        return (named.to_owned(), None);
    }
    listed
        .iter()
        .find_map(|model| {
            let level = named
                .strip_prefix(model.model.as_str())?
                .strip_prefix('-')?;
            model
                .thinking
                .iter()
                .any(|taken| taken == level)
                .then(|| (model.model.clone(), Some(level.to_owned())))
        })
        .unwrap_or_else(|| (named.to_owned(), None))
}

/// The model and level Antigravity says a conversation runs on (`named`), as Steery reports
/// it: the listed model and level ([`run_of`]), and nothing before the driver has a list.
/// Antigravity's own name of a model at a level (`gemini-4-neon-high`) is no model Steery
/// lists, and a session kept on it was refused it on its next turn (2026-12-02: 8 cards on two
/// Macs). A window's state and a hook's moment both say it so.
pub(super) fn said(listed: &[Model], named: Option<&str>) -> (Option<String>, Option<String>) {
    match named.filter(|_| !listed.is_empty()) {
        Some(named) => {
            let (model, level) = run_of(listed, named);
            (Some(model), level)
        }
        None => (None, None),
    }
}

/// Whether `agy models` in `probe` lists anything, within [`WITHIN`]: not where it says it is
/// signed out; refused with its last line where it says nothing of that.
async fn signed_in(binary: &Path, probe: &super::ProbeHome) -> Result<bool, String> {
    let mut command = helper(binary);
    command
        .arg("models")
        .env("HOME", probe.home())
        .current_dir(probe.cwd())
        .stdout(steery_sdk::start::Stdio::null())
        .stderr(steery_sdk::start::Stdio::piped());
    let output = tokio::time::timeout(WITHIN, command.output_async())
        .await
        .map_err(|_| format!("agy models did not answer within {} s", WITHIN.as_secs()))?
        .map_err(|e| format!("agy models did not start: {e}"))?;
    if output.status.success() {
        return Ok(true);
    }
    let said = String::from_utf8_lossy(&output.stderr);
    if SIGNED_OUT
        .iter()
        .any(|signed_out| said.contains(signed_out))
    {
        return Ok(false);
    }
    let last = said
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    Err(format!(
        "agy models exited with {}: {}",
        output.status,
        last.trim()
    ))
}
