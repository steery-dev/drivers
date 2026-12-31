//! `models`: what the harness runs here, each as its `--model` takes it exactly.
//!
//! omp lists its catalog with `omp models --json`, only what its `enabledModels` names where
//! it names any, its default being `modelRoles.default` in its `config.yml`. pi lists its
//! models two ways, both needed: `pi --list-models` prints every model it has a sign-in for,
//! in its own order, and its RPC mode's `get_available_models` says each one's thinking
//! levels and price; `settings.json`'s `enabledModels` filters that scope and its
//! `defaultProvider` / `defaultModel` places the default first.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use steery_driver_common::program::helper;
use steery_sdk::Error;
use steery_sdk::wire::harness::{Model, Models};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};
use tokio::sync::watch;

use crate::harness::Harness;

/// How long the harness has to answer `models`: omp took over 20 s on a Mac that had just
/// started and was swapping.
const LISTED_WITHIN: Duration = Duration::from_secs(25);
/// How long a `start` waits to learn whether omp lists the model it was told to run, where
/// no catalog it listed before names it: inside `start`'s 10 s, with room to answer.
const A_TURN_WAITS: Duration = Duration::from_secs(8);
/// pi's thinking levels, lowest first.
const PI_THINKING: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// The settings pi's catalog and reader run with, in their private folder: none of pi's
/// own tools reaches a model there.
pub const PI_SETTINGS: &str =
    r#"{"extensions":["-builtin:mcp","-builtin:codemode","-builtin:tool-search"]}"#;
/// Confinement flags passed to `pi --list-models` so probing never auto-approves or loads
/// project skills, context files, prompt templates, themes, or sessions.
const PI_LIST_MODELS_ARGS: &[&str] = &[
    "--no-approve",
    "--no-skills",
    "--no-context-files",
    "--no-prompt-templates",
    "--no-themes",
    "--no-session",
    "--list-models",
];

/// The catalog as the harness listed it last, and the ask of it in flight: one per driver,
/// shared by every call.
#[derive(Default, Clone)]
pub struct Catalog(Arc<Kept>);

#[derive(Default)]
struct Kept {
    listed: Mutex<Option<Vec<Model>>>,
    asking: Mutex<Option<Asking>>,
}

/// An ask of the harness's list: `None` while it runs, then what it gave.
type Asking = watch::Receiver<Option<Result<Vec<Model>, String>>>;

impl Catalog {
    /// Ask the harness for its list as the driver starts, so a `start` right after finds it. A
    /// driver the runtime started again had none: the runtime keeps its own list and asks
    /// only after 10 minutes, so each start with a pick ran the list itself within 8 s,
    /// which a Mac under builds missed (2026-10-15 18:10, 13.6 s; 10-14 09:30, over 25 s).
    pub fn warm(&self, harness: Harness, root: &Path) {
        drop(self.asking(harness, root, false));
    }

    /// `models`: every model the harness has a sign-in for, as it lists them, the default
    /// first, each with whose road it is on ([`access`]), and the files whose change changes
    /// the list. `no-binary` where the harness is not here; a list it will not give is
    /// refused with why. Always asked afresh: the runtime asks when what decides the list
    /// changed.
    pub async fn list(&self, harness: Harness, home: &Path, root: &Path) -> Result<Models, Error> {
        self.list_at(harness, home, root, addresses(harness, root).as_ref())
            .await
    }

    /// [`Self::list`], with the providers' `addresses` read already ([`addresses`]).
    pub async fn list_at(
        &self,
        harness: Harness,
        home: &Path,
        root: &Path,
        addresses: Option<&Addresses>,
    ) -> Result<Models, Error> {
        harness.need_binary()?;
        let mut models = answer(self.asking(harness, root, true))
            .await
            .map_err(steery_driver_common::outcome::failed)?;
        access(addresses, &mut models);
        Ok(Models {
            models,
            unlisted: None,
            watch: watched(harness, home, root),
            signed_in: None,
            signed_in_at: None,
        })
    }

    /// Resolve `model` liberally against the harness's catalog, returning the exact native
    /// `provider/id` spelling that `--model` accepts:
    /// 1. Exact id match (case-sensitive, then case-insensitive).
    /// 2. Same canonical bare model across any provider prefix (e.g.
    ///    `openai-gateway/gpt-6.3-astra` → `steery-openai/gpt-6.3-astra`).
    /// 3. Liberal family/alias/version match (`opus` → newest `claude-opus-*`, `opus-5.6` →
    ///    `steery-claude/claude-opus-5-6`, `astra` → newest `gpt-*-astra`) without crossing
    ///    families or conflicting version components.
    ///
    /// A cached catalog that already resolves `model` answers without re-running `omp models`;
    /// only a miss refreshes within [`A_TURN_WAITS`].
    pub async fn resolve(
        &self,
        harness: Harness,
        root: &Path,
        model: &str,
    ) -> Result<Option<String>, String> {
        if let Some(found) = self
            .listed()
            .as_deref()
            .and_then(|models| resolve_in_catalog(models, model))
        {
            return Ok(Some(found));
        }
        let asked = answer(self.asking(harness, root, false));
        let models = tokio::time::timeout(A_TURN_WAITS, asked)
            .await
            .map_err(|_| {
                format!(
                    "{} did not list its models within {} s",
                    harness.id(),
                    A_TURN_WAITS.as_secs()
                )
            })??;
        Ok(resolve_in_catalog(&models, model))
    }

    /// Whether the harness lists no model here, which is how it says no model provider is
    /// signed in: `omp models --json` printed `{"models":[]}` and `pi --list-models` "No
    /// models available. Use /login …" in a home with no sign-in, and each listed Anthropic's
    /// models once `ANTHROPIC_API_KEY` was set (omp 18.12.6, pi 1.0.0). None where it gave
    /// no list. Joins an ask in flight, such as the one the driver starts with.
    pub async fn none(&self, harness: Harness, root: &Path) -> Option<bool> {
        answer(self.asking(harness, root, false))
            .await
            .ok()
            .map(|models| models.is_empty())
    }

    /// The models the harness listed last, as old as that list is: listed now where it has
    /// listed none, and none where that gives none. For a caller that only maps what
    /// `models` says, such as `quota`, which a list from before its last ask serves as well.
    pub async fn known(&self, harness: Harness, root: &Path) -> Vec<Model> {
        if let Some(listed) = self.listed().clone() {
            return listed;
        }
        answer(self.asking(harness, root, false))
            .await
            .unwrap_or_default()
    }

    fn listed(&self) -> std::sync::MutexGuard<'_, Option<Vec<Model>>> {
        self.0.listed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The ask in flight, or a new one where none runs or `afresh`. It runs apart from
    /// whoever waits on it, within [`LISTED_WITHIN`], and a list it gives is kept.
    fn asking(&self, harness: Harness, root: &Path, afresh: bool) -> Asking {
        let mut asking = self.0.asking.lock().unwrap_or_else(|e| e.into_inner());
        if !afresh && let Some(running) = asking.as_ref().filter(|asked| asked.borrow().is_none()) {
            return running.clone();
        }
        let (give, asked) = watch::channel(None);
        let catalog = self.clone();
        let root = root.to_owned();
        tokio::spawn(async move {
            let models = ask(harness, &root).await;
            if let Ok(models) = &models {
                *catalog.listed() = Some(models.clone());
            }
            give.send_replace(Some(models));
        });
        *asking = Some(asked.clone());
        asked
    }
}

/// What `asked` gives once it is done.
async fn answer(mut asked: Asking) -> Result<Vec<Model>, String> {
    let ended = || "the models ask ended without an answer".to_owned();
    let given = Option::clone(&*asked.wait_for(Option::is_some).await.map_err(|_| ended())?);
    given.unwrap_or_else(|| Err(ended()))
}

/// The harness's list as it gives it now, within [`LISTED_WITHIN`].
async fn ask(harness: Harness, root: &Path) -> Result<Vec<Model>, String> {
    let binary = harness
        .binary()
        .ok_or_else(|| format!("{} is not installed here", harness.id()))?;
    Ok(match harness {
        Harness::Omp => {
            let mut models = omp_models(&binary, crate::omp_gateway::is_configured()).await?;
            if let Some(enabled) = crate::harness::omp_list(root, "enabledModels") {
                models = enabled_models(models, &enabled);
            }
            if let Some(default) = omp_default(root, &models)
                && let Some(at) = models.iter().position(|offer| offer.model == default)
            {
                let offer = models.remove(at);
                models.insert(0, offer);
            }
            models
        }
        Harness::Pi => {
            let (rows, defined) = tokio::join!(
                async {
                    let folder = Private::new()?;
                    let printed = said_in(
                        &binary,
                        PI_LIST_MODELS_ARGS,
                        None,
                        None,
                        Some(&folder.0),
                        &[],
                        LISTED_WITHIN,
                    )
                    .await?;
                    Ok::<_, String>(pi_rows(&String::from_utf8_lossy(&printed)))
                },
                pi_catalog(&binary, LISTED_WITHIN),
            );
            let mut models = pi_joined(rows?, defined?)?;
            if let Some(settings) = pi_settings(root) {
                if let Some(enabled) = pi_enabled(&settings) {
                    models = enabled_models(models, &enabled);
                }
                if let Some(default) = pi_default(&settings, &models)
                    && let Some(at) = models.iter().position(|offer| offer.model == default)
                {
                    let offer = models.remove(at);
                    models.insert(0, offer);
                }
            }
            models
        }
    })
}

/// `omp`'s catalog: `omp models --json`, falling back to `omp models refresh --json`
/// when Steery's company gateway is configured and missing from the cached list.
///
/// Always runs inside a clean `0700` [`Private`] probe directory so host/repo workspace files
/// are never discovered during model listing. omp 19+ disables `!command` config value
/// resolution in `omp models --json`, so the gateway's `!printenv STEERY_OMP_GATEWAY_KEY`
/// provider lists no models until `omp models refresh --json` runs with command credentials
/// enabled.
async fn omp_models(binary: &Path, gateway_configured: bool) -> Result<Vec<Model>, String> {
    let folder = Private::new()?;
    let models = omp_offers(
        &said_in(
            binary,
            &["models", "--json", "--no-extensions"],
            None,
            None,
            Some(&folder.0),
            &[],
            LISTED_WITHIN,
        )
        .await?,
    )?;
    let has_gateway = models.iter().any(|offer| {
        matches!(
            offer.provider.as_deref(),
            Some(crate::omp_gateway::PROVIDER | crate::omp_gateway::OPENAI_PROVIDER)
        )
    });
    if gateway_configured
        && !has_gateway
        && let Ok(refreshed) = said_in(
            binary,
            &["models", "refresh", "--json", "--no-extensions"],
            None,
            None,
            Some(&folder.0),
            &[],
            LISTED_WITHIN,
        )
        .await
        .and_then(|bytes| omp_offers(&bytes))
        && !refreshed.is_empty()
    {
        return Ok(refreshed);
    }
    Ok(models)
}

/// What the harness prints on standard output for `args`, optionally overriding
/// `PI_CODING_AGENT_DIR`, `HOME`, and working directory, and scrubbing host provider env vars
/// for isolated per-turn / bundle model resolution.
async fn said_in(
    binary: &Path,
    args: &[&str],
    agent_dir: Option<&Path>,
    home: Option<&Path>,
    cwd: Option<&Path>,
    scrub_env: &[String],
    within: Duration,
) -> Result<Vec<u8>, String> {
    let name = binary
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let mut cmd = helper(binary);
    cmd.args(args).stdout(steery_sdk::start::Stdio::piped());
    for var in scrub_env {
        cmd.env_remove(var);
    }
    if let Some(dir) = agent_dir {
        cmd.env("PI_CODING_AGENT_DIR", dir);
    }
    if let Some(dir) = home {
        cmd.env("HOME", dir);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let output = tokio::time::timeout(within, cmd.output_async())
        .await
        .map_err(|_| {
            format!(
                "{name} did not list its models within {} s",
                within.as_secs()
            )
        })?
        .map_err(|e| format!("{name} {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "{name} {} exited with {}",
            args.join(" "),
            output.status
        ));
    }
    Ok(output.stdout)
}

/// `{"models": [{provider, id, selector, name, thinking, cost}]}`: each by its selector,
/// `provider/id`, which is what `--model` takes exactly, at `cost.input` dollars per
/// million input tokens where omp prices it.
fn omp_offers(printed: &[u8]) -> Result<Vec<Model>, String> {
    let listed: Value =
        serde_json::from_slice(printed).map_err(|e| format!("omp models said no JSON: {e}"))?;
    let rows = listed
        .get("models")
        .and_then(Value::as_array)
        .ok_or("omp models has no models array")?;
    rows.iter()
        .map(|row| {
            let selector = row
                .get("selector")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or("omp model has no selector")?;
            let label = row
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty() && *name != selector);
            let thinking = match row.get("thinking") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(levels)) => levels
                    .iter()
                    .map(|level| {
                        level
                            .as_str()
                            .filter(|level| !level.is_empty())
                            .map(str::to_owned)
                            .ok_or("omp model has an invalid thinking level")
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                _ => return Err("omp model has invalid thinking levels".to_owned()),
            };
            Ok(Model {
                provider: row
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                model: selector.to_owned(),
                label: label.map(str::to_owned),
                thinking,
                cost: price(row),
                runs: Vec::new(),
                access: None,
            })
        })
        .collect()
}

/// `cost.input`, US dollars per million input tokens, where it is a price.
fn price(model: &Value) -> Option<f64> {
    model
        .pointer("/cost/input")
        .and_then(Value::as_f64)
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

/// Of a pi-family catalog, the models `enabledModels` names: both omp and pi offer only
/// those in their picker and model cycling, while `--list-models` / `omp models` lists every
/// model whatever it says. An entry names models as `resolveModelScope` reads it, case aside:
/// a glob (`*`, `?`, `[…]`) those whose `provider/id` or id it matches; else the one whose
/// selector or id it is, with or without a `:<thinking>` suffix; else, where it is exactly
/// none, those whose id holds it (within its provider where it names one). Entries naming
/// nothing leave the catalog whole.
fn enabled_models(models: Vec<Model>, enabled: &[String]) -> Vec<Model> {
    let selectors: Vec<String> = models
        .iter()
        .map(|model| model.model.to_lowercase())
        .collect();
    let id = |selector: &str| -> usize { selector.find('/').map_or(0, |at| at + 1) };
    let mut kept = vec![false; models.len()];
    for entry in enabled.iter().map(|entry| entry.to_lowercase()) {
        let mut mark = |names: &dyn Fn(&str, &str) -> bool| -> bool {
            let mut any = false;
            for (at, selector) in selectors.iter().enumerate() {
                if names(selector, &selector[id(selector)..]) {
                    kept[at] = true;
                    any = true;
                }
            }
            any
        };
        if entry.contains(['*', '?', '[']) {
            mark(&|selector, id| glob(&entry, selector) || glob(&entry, id));
            continue;
        }
        let base = entry
            .rsplit_once(':')
            .map_or(entry.as_str(), |(base, _)| base);
        if mark(&|selector, id| entry == selector || entry == id)
            || mark(&|selector, id| base == selector || base == id)
        {
            continue;
        }
        match base.split_once('/') {
            Some((provider, rest)) => mark(&|selector, id| {
                selector
                    .strip_prefix(provider)
                    .is_some_and(|after| after.starts_with('/'))
                    && id.contains(rest)
            }),
            None => mark(&|_, id| id.contains(base)),
        };
    }
    if !kept.contains(&true) {
        return models;
    }
    models
        .into_iter()
        .zip(kept)
        .filter_map(|(model, kept)| kept.then_some(model))
        .collect()
}

/// Whether `pattern` matches all of `text`: `*` any run, `?` one character, `[…]` one of a
/// set or range, `[!…]` one outside it.
fn glob(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    // The one class at `at` (just past its `[`): whether `c` is in it, and where it ends.
    let class = |at: usize, c: char| -> Option<(bool, usize)> {
        let negated = matches!(pattern.get(at), Some('!' | '^'));
        let mut i = at + usize::from(negated);
        let mut found = false;
        let mut first = true;
        while let Some(&p) = pattern.get(i) {
            if p == ']' && !first {
                return Some((found != negated, i + 1));
            }
            if pattern.get(i + 1) == Some(&'-') && pattern.get(i + 2).is_some_and(|&e| e != ']') {
                found |= (p..=pattern[i + 2]).contains(&c);
                i += 3;
            } else {
                found |= p == c;
                i += 1;
            }
            first = false;
        }
        None
    };
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        let step = match pattern.get(p) {
            Some('*') => {
                star = Some((p, t));
                p += 1;
                continue;
            }
            Some('?') => Some(p + 1),
            Some('[') => class(p + 1, text[t]).and_then(|(hit, end)| hit.then_some(end)),
            Some(&c) => (c == text[t]).then_some(p + 1),
            None => None,
        };
        match (step, star) {
            (Some(next), _) => {
                p = next;
                t += 1;
            }
            (None, Some((at, from))) => {
                p = at + 1;
                t = from + 1;
                star = Some((at, from + 1));
            }
            (None, None) => return false,
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

/// The model omp runs when told none: `modelRoles.default` in its `config.yml`, a
/// selector with its thinking level after a `:`, where that names one it lists.
fn omp_default(root: &Path, models: &[Model]) -> Option<String> {
    let named = crate::harness::omp_setting(root, "modelRoles", "default")?;
    let listed = |selector: &str| models.iter().any(|offer| offer.model == selector);
    if listed(&named) {
        return Some(named);
    }
    let (selector, _level) = named.rsplit_once(':')?;
    listed(selector).then(|| selector.to_owned())
}

/// pi's global `settings.json` in `root`, parsed where present.
fn pi_settings(root: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(root.join("settings.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// The `enabledModels` patterns from pi's `settings.json`, where non-empty.
fn pi_enabled(settings: &Value) -> Option<Vec<String>> {
    let listed: Vec<String> = settings
        .get("enabledModels")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect();
    (!listed.is_empty()).then_some(listed)
}

/// The model pi runs by default: `defaultProvider` + `defaultModel` in `settings.json`,
/// where that names one it lists.
fn pi_default(settings: &Value, models: &[Model]) -> Option<String> {
    let model = settings
        .get("defaultModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let provider = settings
        .get("defaultProvider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let listed = |selector: &str| models.iter().any(|offer| offer.model == selector);
    if let Some(provider) = provider {
        let full = format!("{provider}/{model}");
        if listed(&full) {
            return Some(full);
        }
    }
    if listed(model) {
        return Some(model.to_owned());
    }
    models
        .iter()
        .find(|offer| {
            offer
                .model
                .split_once('/')
                .is_some_and(|(_, id)| id == model)
        })
        .map(|offer| offer.model.clone())
}

/// One row of `pi --list-models`: the model as `provider/model`, and whether it thinks
/// where the table says.
#[derive(Debug, PartialEq)]
struct Row {
    model: String,
    thinks: Option<bool>,
}

/// The table `pi --list-models` prints: a heading whose first two columns are `provider`
/// and `model`, then one row per model, columns split on whitespace. `None` where no
/// heading was printed.
fn pi_rows(printed: &str) -> Option<Vec<Row>> {
    let mut thinking = None;
    let mut headed = false;
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    for line in printed.lines() {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 2 {
            continue;
        }
        if columns[0].eq_ignore_ascii_case("provider") && columns[1].eq_ignore_ascii_case("model") {
            headed = true;
            thinking = columns
                .iter()
                .position(|column| column.eq_ignore_ascii_case("thinking"));
            continue;
        }
        let named = |word: &str| {
            !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        };
        if !headed || !named(columns[0]) {
            continue;
        }
        let model = format!("{}/{}", columns[0], columns[1]);
        if !seen.insert(model.clone()) {
            continue;
        }
        let thinks = thinking
            .and_then(|at| columns.get(at))
            .and_then(|said| match *said {
                "yes" => Some(true),
                "no" => Some(false),
                _ => None,
            });
        rows.push(Row { model, thinks });
    }
    headed.then_some(rows)
}

/// pi's catalog over its RPC mode: `get_available_models`, asked of a pi that loads its
/// extensions (providers may come from them) and nothing else, in a private folder.
async fn pi_catalog(binary: &Path, within: Duration) -> Result<Vec<Value>, String> {
    let folder = Private::new()?;
    let mut child = helper(binary)
        .args([
            "--mode",
            "rpc",
            "--no-session",
            "--no-tools",
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--approve",
        ])
        .current_dir(&folder.0)
        .stdin(steery_sdk::start::Stdio::piped())
        .stdout(steery_sdk::start::Stdio::piped())
        .spawn_async()
        .map_err(|e| format!("pi --mode rpc: {e}"))?;
    let asked = async {
        let mut stdin = child.stdin.take().ok_or("pi did not take the input")?;
        stdin
            .write_all(b"{\"id\":\"steery-models\",\"type\":\"get_available_models\"}\n")
            .await
            .map_err(|e| format!("pi --mode rpc: {e}"))?;
        let stdout = child.stdout.take().ok_or("pi printed nothing")?;
        let mut lines = tokio::io::BufReader::new(stdout).lines();
        while let Some(line) = lines
            .next_line()
            .await
            .map_err(|e| format!("pi --mode rpc: {e}"))?
        {
            let Ok(answer) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if answer.get("type").and_then(Value::as_str) != Some("response")
                || answer.get("id").and_then(Value::as_str) != Some("steery-models")
            {
                continue;
            }
            if answer.get("success").and_then(Value::as_bool) != Some(true) {
                return Err(format!(
                    "pi refused get_available_models: {}",
                    answer
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("no reason given")
                ));
            }
            return answer
                .pointer("/data/models")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| "pi's get_available_models named no models".to_owned());
        }
        Err("pi ended without listing its models".to_owned())
    };
    let answer = tokio::time::timeout(within, asked)
        .await
        .map_err(|_| format!("pi did not list its models within {} s", within.as_secs()))?;
    let _ = child.kill().await;
    answer
}

/// The thinking levels pi offers for a model of its catalog: `off` alone where it does not
/// reason; otherwise every level its `thinkingLevelMap` does not turn off, `xhigh` and
/// `max` only where the map names them.
fn pi_levels(model: &Value) -> Vec<String> {
    if model.get("reasoning").and_then(Value::as_bool) != Some(true) {
        return vec!["off".into()];
    }
    let map = model.get("thinkingLevelMap");
    PI_THINKING
        .iter()
        .filter(|level| match map.and_then(|map| map.get(**level)) {
            Some(Value::Null) => false,
            Some(_) => true,
            None => !matches!(**level, "xhigh" | "max"),
        })
        .map(|level| (*level).to_owned())
        .collect()
}

/// pi's list: the table's models in its order, each with the catalog's levels and price,
/// else `off` alone where the table says it does not think, else none (it runs at pi's
/// own); then the catalog's models the table left out.
fn pi_joined(rows: Option<Vec<Row>>, defined: Vec<Value>) -> Result<Vec<Model>, String> {
    let mut catalog = Vec::new();
    for model in &defined {
        let (Some(provider), Some(id)) = (
            model.get("provider").and_then(Value::as_str),
            model.get("id").and_then(Value::as_str),
        ) else {
            return Err("pi's catalog has a model with no provider or id".into());
        };
        catalog.push((format!("{provider}/{id}"), pi_levels(model), price(model)));
    }
    let Some(rows) = rows else {
        if catalog.is_empty() {
            return Ok(Vec::new());
        }
        return Err(format!(
            "pi --list-models printed no table, but pi's RPC names {} models",
            catalog.len()
        ));
    };
    let offer = |model: String, thinking: Vec<String>, cost: Option<f64>| Model {
        provider: model
            .split_once('/')
            .map(|(provider, _)| provider.to_owned()),
        model,
        label: None,
        thinking,
        cost,
        runs: Vec::new(),
        access: None,
    };
    let mut models: Vec<Model> = rows
        .into_iter()
        .map(
            |row| match catalog.iter().find(|(model, _, _)| *model == row.model) {
                Some((_, levels, cost)) => offer(row.model, levels.clone(), *cost),
                None if row.thinks == Some(false) => offer(row.model, vec!["off".into()], None),
                None => offer(row.model, Vec::new(), None),
            },
        )
        .collect();
    for (model, levels, cost) in catalog {
        if !models.iter().any(|offer| offer.model == model) {
            models.push(offer(model, levels, cost));
        }
    }
    Ok(models)
}

/// A private folder of this driver's, removed when dropped, holding pi's settings for a
/// run that must reach nothing of the person's.
pub struct Private(pub PathBuf);

impl Private {
    pub fn new() -> Result<Self, String> {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let folder = std::env::temp_dir().join(format!(
            "steery-pi-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&folder)
            .and_then(|()| std::fs::create_dir(folder.join(".pi")))
            .and_then(|()| std::fs::write(folder.join(".pi/settings.json"), PI_SETTINGS))
            .map_err(|e| format!("{}: {e}", folder.display()))?;
        Ok(Self(folder))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Says on each of `models` whose road it is on, by its provider: one with an address
/// ([`address`]) is whose that address is ([`steery_driver_common::access::at`]:
/// OpenRouter's or Copilot's is another company's, a company's gateway its own); else whose
/// the built-in provider is ([`steery_driver_common::access::of_provider`]). A built-in
/// provider the person only tuned there (its models, its key) keeps its own road. None where
/// the models file is there but does not parse, and for a provider neither names.
fn access(addresses: Option<&Addresses>, models: &mut [Model]) {
    use steery_driver_common::access::{at, google_made, of_provider};
    for model in models {
        model.access = addresses.and_then(|addresses| {
            let provider = model.provider.as_deref()?;
            let google = google_made(&model.model);
            match address(addresses, model) {
                Some(address) => at(address, google),
                None => of_provider(provider, google),
            }
        });
    }
}

/// Each provider's address in the harness's models file, by name ([`addresses`]).
pub type Addresses = BTreeMap<String, String>;

/// The built-in providers whose own address the driver knows, as omp and pi name them.
const BUILT_IN: [(&str, &str); 4] = [
    ("anthropic", steery_driver_common::anthropic::API),
    ("openai", "https://api.openai.com"),
    ("google", steery_driver_common::access::GEMINI_API),
    ("openrouter", "https://openrouter.ai"),
];

/// The address the harness sends `model`'s turns to: its provider's in `addresses`, else a
/// built-in provider's own ([`BUILT_IN`]); none for any other provider.
pub fn address<'a>(addresses: &'a Addresses, model: &Model) -> Option<&'a str> {
    let provider = model.provider.as_deref()?;
    addresses.get(provider).map(String::as_str).or_else(|| {
        BUILT_IN
            .iter()
            .find(|(name, _)| *name == provider)
            .map(|(_, address)| *address)
    })
}

/// The proxy variables the harness's turns get ([`steery_driver_common::reach::proxies`]):
/// omp's environment, else the first of its `.env` files ([`env_files`]) that sets each, as
/// omp loads them below its environment; pi's environment alone.
pub fn proxies(harness: Harness, home: &Path, root: &Path) -> steery_driver_common::reach::Proxies {
    let files: Vec<BTreeMap<String, String>> = env_files(harness, home, root)
        .iter()
        .filter_map(|file| {
            Some(
                dotenvy::from_path_iter(file)
                    .ok()?
                    .filter_map(Result::ok)
                    .collect(),
            )
        })
        .collect();
    steery_driver_common::reach::proxies(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| files.iter().find_map(|file| file.get(name).cloned()))
    })
}

/// The `.env` files the harness takes variables from: omp's in its agent folder, its config
/// folder and home; none for pi.
fn env_files(harness: Harness, home: &Path, root: &Path) -> Vec<PathBuf> {
    match harness {
        Harness::Omp => {
            let mut files = vec![root.join(".env")];
            if let Ok(base) = harness.base(home) {
                files.push(base.join(".env"));
            }
            files.push(home.join(".env"));
            files
        }
        Harness::Pi => Vec::new(),
    }
}

/// Each provider that the harness's models file in `root` gives an address (`baseUrl`), by
/// name: omp's `models.yml`, else `models.yaml`, else `models.json`, the one it reads; pi's
/// `models.json`. `{"providers": {"<name>": {"baseUrl": …}}}`, in YAML with its merge keys.
/// Empty where there is no file; none where one is there but unreadable or does not parse.
pub fn addresses(harness: Harness, root: &Path) -> Option<Addresses> {
    let names: &[&str] = match harness {
        Harness::Omp => &["models.yml", "models.yaml", "models.json"],
        Harness::Pi => &["models.json"],
    };
    let mut read = names
        .iter()
        .filter_map(|name| match std::fs::read_to_string(root.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            text => Some((*name, text)),
        });
    let Some((name, text)) = read.next() else {
        return Some(BTreeMap::new());
    };
    let text = text.ok()?;
    let file: Value = if name.ends_with(".json") {
        serde_json::from_str(&text).ok()?
    } else {
        crate::harness::yaml(&text)?
    };
    let Some(providers) = file
        .get("providers")
        .filter(|providers| !providers.is_null())
    else {
        return Some(BTreeMap::new());
    };
    Some(
        providers
            .as_object()?
            .iter()
            .filter_map(|(name, provider)| {
                let address = provider.get("baseUrl")?.as_str()?.trim();
                (!address.is_empty()).then(|| (name.clone(), address.to_owned()))
            })
            .collect(),
    )
}

/// Resolve `wanted` liberally against `models`, returning the native `provider/id` entry
/// via the canonical [`steery_sdk::model_match`] rules (including `DISTINCT_MODEL_WORDS`).
pub fn resolve_in_catalog(models: &[Model], wanted: &str) -> Option<String> {
    steery_sdk::model_match::resolve_in_models(models, wanted).map(str::to_owned)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FamilyHint {
    Claude,
    OpenAi,
    Gemini,
    Other,
}

fn family_hint(spelled: &str) -> FamilyHint {
    let (core, _) = steery_sdk::model_match::core_and_versions(spelled);
    if core
        .iter()
        .any(|w| matches!(w.as_str(), "claude" | "opus" | "sonnet" | "haiku" | "fable"))
    {
        FamilyHint::Claude
    } else if core.iter().any(|w| {
        matches!(
            w.as_str(),
            "gpt" | "astra" | "sol" | "luna" | "terra" | "codex" | "o1" | "o3" | "o4"
        )
    }) {
        FamilyHint::OpenAi
    } else if core.iter().any(|w| {
        matches!(
            w.as_str(),
            "gemini" | "neon" | "carbon" | "helium" | "hydrogen"
        )
    }) {
        FamilyHint::Gemini
    } else {
        FamilyHint::Other
    }
}

fn provider_compat_score(
    name: &str,
    provider: &Value,
    req_provider: Option<&str>,
    hint: FamilyHint,
) -> Option<u8> {
    let name_l = name.to_ascii_lowercase();
    let api_l = provider
        .get("api")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let base_l = provider
        .get("baseUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let models = provider
        .get("models")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_family_model = |target: FamilyHint| {
        models.iter().any(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| family_hint(id) == target)
        })
    };
    let is_exact_provider = req_provider.is_some_and(|p| p.eq_ignore_ascii_case(name));
    let is_proxy = base_l.contains("proxy.steery.dev")
        || name_l.contains("steery")
        || name_l.contains("gateway")
        || name_l.contains("proxy");
    match hint {
        FamilyHint::Claude => {
            let compatible = api_l.contains("anthropic")
                || name_l.contains("claude")
                || name_l.contains("anthropic")
                || has_family_model(FamilyHint::Claude);
            if !compatible {
                return None;
            }
            Some(if is_exact_provider {
                0
            } else if name_l.contains("claude") || api_l.contains("anthropic") {
                if is_proxy { 1 } else { 2 }
            } else {
                3
            })
        }
        FamilyHint::OpenAi => {
            let compatible = api_l.contains("openai")
                || name_l.contains("openai")
                || name_l.contains("codex")
                || has_family_model(FamilyHint::OpenAi);
            if !compatible {
                return None;
            }
            Some(if is_exact_provider {
                0
            } else if name_l.contains("openai") || api_l.contains("openai") {
                if is_proxy { 1 } else { 2 }
            } else {
                3
            })
        }
        FamilyHint::Gemini => {
            let compatible = api_l.contains("google")
                || api_l.contains("gemini")
                || name_l.contains("google")
                || name_l.contains("gemini")
                || has_family_model(FamilyHint::Gemini);
            if !compatible {
                return None;
            }
            Some(if is_exact_provider { 0 } else { 1 })
        }
        FamilyHint::Other => {
            if is_exact_provider {
                Some(0)
            } else if is_proxy && !models.is_empty() {
                Some(2)
            } else {
                None
            }
        }
    }
}

/// Explicit allowlist of auth files symlinked from an active `omp` agent directory into a
/// per-turn synthesized `PI_CODING_AGENT_DIR` (`<folder>/omp-agent`). Excludes personal
/// `extensions/`, `skills/`, `plugins/`, `prompts/`, `rules/`, `mcp.json`, `mcp-auth.json`,
/// `mcp-cache.json`, `AGENTS.md`, `CLAUDE.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`, caches, and
/// unrelated databases.
const OMP_ALLOWED_AGENT_ENTRIES: &[&str] = &[
    "agent.db",
    "agent.db-wal",
    "agent.db-shm",
    "auth.json",
    ".env",
];

fn load_models_file(harness: Harness, root: &Path) -> Option<(&'static str, Value)> {
    let names: &[&str] = match harness {
        Harness::Omp => &["models.yml", "models.yaml", "models.json"],
        Harness::Pi => &["models.json"],
    };
    let (models_file_name, raw_text) = names.iter().find_map(|name| {
        std::fs::read_to_string(root.join(name))
            .ok()
            .map(|text| (*name, text))
    })?;
    let parsed: Value = if models_file_name.ends_with(".json") {
        serde_json::from_str(&raw_text).ok()?
    } else {
        crate::harness::yaml(&raw_text)?
    };
    Some((models_file_name, parsed))
}

fn pick_omp_synthesis_provider(
    providers: &serde_json::Map<String, Value>,
    req_provider: Option<&str>,
    bare: &str,
) -> Option<String> {
    let hint = family_hint(bare);
    providers
        .iter()
        .filter_map(|(name, cfg)| {
            provider_compat_score(name, cfg, req_provider, hint).map(|score| (score, name.clone()))
        })
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, name)| name)
}

/// Standard API key env vars for built-in providers.
fn provider_env_vars(provider: &str) -> &'static [&'static str] {
    match provider.to_ascii_lowercase().as_str() {
        "anthropic" => &["ANTHROPIC_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "google" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        _ => &[],
    }
}

/// Built-in providers whose API keys can come from environment variables without `auth.json`.
fn pi_provider_env_authenticated(provider: &str) -> bool {
    provider_env_vars(provider)
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()))
}

/// Whether `root/.env` sets a non-empty standard API key for `provider`.
fn omp_dotenv_authenticated(root: &Path, provider: &str) -> bool {
    let vars = provider_env_vars(provider);
    if vars.is_empty() {
        return false;
    }
    let Ok(entries) = dotenvy::from_path_iter(root.join(".env")) else {
        return false;
    };
    entries.flatten().any(|(key, value)| {
        !value.trim().is_empty() && vars.iter().any(|expected| key.eq_ignore_ascii_case(expected))
    })
}

/// Providers authenticated in `root/auth.json` (non-null entries), lowercased for lookup.
fn pi_auth_providers(root: &Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(root.join("auth.json")) else {
        return BTreeSet::new();
    };
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
        return BTreeSet::new();
    };
    map.into_iter()
        .filter(|(_, val)| !val.is_null())
        .map(|(name, _)| name.to_ascii_lowercase())
        .collect()
}

/// Whether `provider` is authenticated for `harness` in `root`:
/// - non-null entry in `root/auth.json` (both `pi` and `omp`),
/// - for `omp`, presence of `root/agent.db` (SQLite OAuth/credential store) or a matching key in `root/.env`,
/// - or standard provider API key env vars when `allow_env_auth` is true (unbundled host turns).
pub fn has_authenticated_provider(
    harness: Harness,
    root: &Path,
    provider: &str,
    allow_env_auth: bool,
) -> bool {
    pi_auth_providers(root).contains(&provider.to_ascii_lowercase())
        || (harness == Harness::Omp
            && (root.join("agent.db").is_file() || omp_dotenv_authenticated(root, provider)))
        || (allow_env_auth && pi_provider_env_authenticated(provider))
}

/// Check whether `root`'s on-disk model definitions already define a model matching `requested`
/// that is also permitted by `enabledModels`.
///
/// For `omp`, reads `models.{yml,yaml,json}`. For `pi`, reads custom providers in `models.json`
/// plus authenticated built-in providers cached in `models-store.json` (matching `auth.json`,
/// `models.json`, or — only when `allow_env_auth` is true — standard provider API key env vars).
pub fn find_defined_model(
    harness: Harness,
    root: &Path,
    requested: &str,
    allow_env_auth: bool,
) -> Option<String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return None;
    }
    let mut offers = Vec::new();
    let mut seen = BTreeSet::new();
    let mut configured_providers = BTreeSet::new();
    if let Some((_, parsed)) = load_models_file(harness, root)
        && let Some(providers) = parsed.get("providers").and_then(Value::as_object)
    {
        for (provider_name, cfg) in providers {
            configured_providers.insert(provider_name.to_ascii_lowercase());
            let Some(models) = cfg.get("models").and_then(Value::as_array) else {
                continue;
            };
            for entry in models {
                let Some(id) = entry.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let selector = format!("{provider_name}/{id}");
                if !seen.insert(selector.to_ascii_lowercase()) {
                    continue;
                }
                offers.push(Model {
                    provider: Some(provider_name.clone()),
                    model: selector,
                    label: entry.get("name").and_then(Value::as_str).map(str::to_owned),
                    thinking: Vec::new(),
                    cost: None,
                    runs: Vec::new(),
                    access: None,
                });
            }
        }
    }
    if harness == Harness::Pi
        && let Ok(text) = std::fs::read_to_string(root.join("models-store.json"))
        && let Ok(Value::Object(store)) = serde_json::from_str::<Value>(&text)
    {
        let authed = pi_auth_providers(root);
        for (provider_name, entry) in store {
            let lower = provider_name.to_ascii_lowercase();
            let active = authed.contains(&lower)
                || configured_providers.contains(&lower)
                || (allow_env_auth && pi_provider_env_authenticated(&provider_name));
            if !active {
                continue;
            }
            let Some(models) = entry.get("models").and_then(Value::as_array) else {
                continue;
            };
            for model in models {
                let Some(id) = model.get("id").and_then(Value::as_str) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let selector = format!("{provider_name}/{id}");
                if !seen.insert(selector.to_ascii_lowercase()) {
                    continue;
                }
                offers.push(Model {
                    provider: Some(provider_name.clone()),
                    model: selector,
                    label: model.get("name").and_then(Value::as_str).map(str::to_owned),
                    thinking: Vec::new(),
                    cost: None,
                    runs: Vec::new(),
                    access: None,
                });
            }
        }
    }
    if offers.is_empty() {
        return None;
    }
    let enabled = match harness {
        Harness::Omp => crate::harness::omp_list(root, "enabledModels"),
        Harness::Pi => pi_settings(root).and_then(|s| pi_enabled(&s)),
    };
    if let Some(enabled) = enabled {
        offers = enabled_models(offers, &enabled);
    }
    resolve_in_catalog(&offers, requested)
}

/// Resolve `requested` against the harness's live model catalog inside `agent_dir` (including
/// built-in OAuth/API-key providers not listed in `models.json` or `models.yml`).
///
/// Always runs inside the clean probe working directory `cwd` (never the untrusted repository
/// cwd), scrubs all canonical host AI-provider/base-URL/profile env vars, and passes confinement
/// flags for `pi`.
pub async fn resolve_live_model(
    harness: Harness,
    binary: &Path,
    agent_dir: &Path,
    home: Option<&Path>,
    cwd: &Path,
    requested: &str,
) -> Result<Option<String>, String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Ok(None);
    }
    let scrub_env = crate::bundle_scrub_env();
    let models = match harness {
        Harness::Omp => {
            let stdout = said_in(
                binary,
                &["models", "--json", "--no-extensions"],
                Some(agent_dir),
                home,
                Some(cwd),
                &scrub_env,
                A_TURN_WAITS,
            )
            .await?;
            let mut models = omp_offers(&stdout)?;
            if let Some(enabled) = crate::harness::omp_list(agent_dir, "enabledModels") {
                models = enabled_models(models, &enabled);
            }
            models
        }
        Harness::Pi => {
            let stdout = said_in(
                binary,
                PI_LIST_MODELS_ARGS,
                Some(agent_dir),
                home,
                Some(cwd),
                &scrub_env,
                A_TURN_WAITS,
            )
            .await?;
            let mut models: Vec<Model> = pi_rows(&String::from_utf8_lossy(&stdout))
                .unwrap_or_default()
                .into_iter()
                .map(|row| Model {
                    provider: row
                        .model
                        .split_once('/')
                        .map(|(provider, _)| provider.to_owned()),
                    model: row.model,
                    label: None,
                    thinking: Vec::new(),
                    cost: None,
                    runs: Vec::new(),
                    access: None,
                })
                .collect();
            if let Some(enabled) = pi_settings(agent_dir).and_then(|s| pi_enabled(&s)) {
                models = enabled_models(models, &enabled);
            }
            models
        }
    };
    if models.is_empty() {
        return Ok(None);
    }
    // Keep deterministic tie-breaking order from the harness's own list.
    Ok(resolve_in_catalog(&models, requested))
}

/// Synthesize a per-turn isolated `PI_CODING_AGENT_DIR` (`<folder>/omp-agent`) when `omp` does
/// not yet configure `requested` in `root/models.{yml,yaml,json}`, adding the model under the
/// best compatible provider in the isolated copy and symlinking only [`OMP_ALLOWED_AGENT_ENTRIES`]
/// plus `sessions/` so personal extensions, skills, plugins, and MCP configs never leak.
pub fn synthesize_isolated_omp_model(
    root: &Path,
    folder: &Path,
    requested: &str,
) -> Result<Option<(PathBuf, String)>, String> {
    let requested = requested.trim();
    if requested.is_empty() {
        return Ok(None);
    }
    let (req_provider, raw_bare) = steery_sdk::model_match::split_provider(requested);
    let bare = steery_sdk::model_match::strip_model_suffix(raw_bare).trim();
    if bare.is_empty() {
        return Ok(None);
    }
    let Some((models_file_name, mut parsed)) = load_models_file(Harness::Omp, root) else {
        return Ok(None);
    };
    let Some(providers) = parsed.get_mut("providers").and_then(Value::as_object_mut) else {
        return Ok(None);
    };
    let hint = family_hint(bare);
    let Some(chosen_provider) = pick_omp_synthesis_provider(providers, req_provider, bare) else {
        return Ok(None);
    };
    let Some(provider_obj) = providers
        .get_mut(&chosen_provider)
        .and_then(Value::as_object_mut)
    else {
        return Ok(None);
    };
    let existing_models = provider_obj
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let already_present = existing_models.iter().any(|entry| {
        entry
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| steery_sdk::model_match::same_bare_model(id, bare))
    });
    if !already_present {
        // Clone capabilities (thinking, promptCache, compat, cost, contextWindow, maxTokens)
        // from the newest sibling model in the same family under this provider when available.
        let template = existing_models
            .iter()
            .filter(|m| {
                m.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| family_hint(id) == hint)
            })
            .max_by_key(|m| {
                m.get("id")
                    .and_then(Value::as_str)
                    .map(|id| steery_sdk::model_match::core_and_versions(id).1)
                    .unwrap_or_default()
            })
            .or_else(|| existing_models.first());
        let mut entry = match template.and_then(Value::as_object) {
            Some(obj) => obj.clone(),
            None => {
                let mut map = serde_json::Map::new();
                map.insert("reasoning".into(), Value::Bool(true));
                map.insert("input".into(), serde_json::json!(["text", "image"]));
                map.insert("contextWindow".into(), serde_json::json!(1_000_000));
                map.insert("maxTokens".into(), serde_json::json!(128_000));
                map
            }
        };
        entry.insert("id".into(), Value::String(bare.to_owned()));
        entry.insert("name".into(), Value::String(bare.to_owned()));
        let mut next_models = existing_models;
        next_models.push(Value::Object(entry));
        provider_obj.insert("models".into(), Value::Array(next_models));
    }
    let agent_dir = folder.join("omp-agent");
    if agent_dir.exists() {
        std::fs::remove_dir_all(&agent_dir)
            .map_err(|e| format!("cannot reset {}: {e}", agent_dir.display()))?;
    }
    std::fs::create_dir_all(&agent_dir)
        .map_err(|e| format!("cannot create {}: {e}", agent_dir.display()))?;
    let real_sessions = root.join("sessions");
    if real_sessions.symlink_metadata().is_err() && root.is_dir() {
        let _ = std::fs::create_dir_all(&real_sessions);
    }
    let synthesized_id = format!("{chosen_provider}/{bare}");
    for name in OMP_ALLOWED_AGENT_ENTRIES {
        let src = root.join(name);
        if src.symlink_metadata().is_ok() {
            steery_driver_common::isolation::symlink_replace(&src, &agent_dir.join(name))?;
        }
    }
    if real_sessions.is_dir() || real_sessions.symlink_metadata().is_ok() {
        steery_driver_common::isolation::symlink_replace(
            &real_sessions,
            &agent_dir.join("sessions"),
        )?;
    }
    let serialized_models = if models_file_name.ends_with(".json") {
        serde_json::to_string_pretty(&parsed)
            .map_err(|e| format!("cannot serialize isolated models.json: {e}"))?
    } else {
        serde_yaml_ng::to_string(&parsed)
            .map_err(|e| format!("cannot serialize isolated models.yml: {e}"))?
    };
    write_private_file(
        &agent_dir.join(models_file_name),
        serialized_models.as_bytes(),
    )?;

    // Mirror config.yml/config.yaml: if `enabledModels` is non-empty, ensure the synthesized
    // model is enabled inside the isolated copy without touching the user's real config.yml.
    if let Some((cfg_name, cfg_path)) = ["config.yml", "config.yaml"]
        .iter()
        .map(|name| (*name, root.join(name)))
        .find(|(_, path)| path.symlink_metadata().is_ok())
    {
        let mut wrote_custom_cfg = false;
        if let Ok(cfg_text) = std::fs::read_to_string(&cfg_path)
            && let Some(mut cfg_val) = crate::harness::yaml(&cfg_text)
            && let Some(enabled) = cfg_val
                .get_mut("enabledModels")
                .and_then(Value::as_array_mut)
            && !enabled.is_empty()
        {
            if !enabled
                .iter()
                .any(|v| v.as_str().is_some_and(|s| s == synthesized_id))
            {
                enabled.push(Value::String(synthesized_id.clone()));
            }
            if let Ok(serialized_cfg) = serde_yaml_ng::to_string(&cfg_val) {
                write_private_file(&agent_dir.join(cfg_name), serialized_cfg.as_bytes())?;
                wrote_custom_cfg = true;
            }
        }
        if !wrote_custom_cfg {
            steery_driver_common::isolation::symlink_replace(&cfg_path, &agent_dir.join(cfg_name))?;
        }
    }
    Ok(Some((agent_dir, synthesized_id)))
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        file.write_all(bytes)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }
}

/// The files whose change changes what the harness lists. omp: its configuration and
/// model files and the `.env` files it takes provider keys from, in its agent folder, its
/// config folder and home; its stored sign-ins live in `agent.db`, which every
/// conversation writes. pi: its models, sign-ins and settings, its release, and its
/// extensions, which may bring providers.
fn watched(harness: Harness, home: &Path, root: &Path) -> Vec<PathBuf> {
    match harness {
        Harness::Omp => {
            let mut files: Vec<PathBuf> = [
                "config.yml",
                "config.yaml",
                "models.yml",
                "models.yaml",
                "models.json",
            ]
            .iter()
            .map(|name| root.join(name))
            .collect();
            files.extend(env_files(harness, home, root));
            files
        }
        Harness::Pi => [
            "models.json",
            "auth.json",
            "settings.json",
            "install/current-version",
            "extensions",
        ]
        .iter()
        .map(|name| root.join(name))
        .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// pi's table is read from its heading on, a row a provider could not be is no model,
    /// and the catalog's levels and price come with each; a model the table left out
    /// follows it.
    #[test]
    fn pi_lists_its_table_with_its_catalogs_levels() {
        let printed = "Some banner\n\
                       provider   model            context  thinking\n\
                       anthropic  claude-opus-5    200K     yes\n\
                       openai     gpt-6-mini       400K     no\n\
                       local      tiny             8K       ?\n\
                       anthropic  claude-opus-5    200K     yes\n";
        let rows = pi_rows(printed).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[1].thinks, Some(false));
        let defined = vec![
            json!({"provider": "anthropic", "id": "claude-opus-5", "reasoning": true,
                   "thinkingLevelMap": {"minimal": null, "xhigh": "max"}, "cost": {"input": 5.0}}),
            json!({"provider": "google", "id": "gemini-4", "reasoning": false}),
        ];
        let models = pi_joined(Some(rows), defined).unwrap();
        let names: Vec<&str> = models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(
            names,
            [
                "anthropic/claude-opus-5",
                "openai/gpt-6-mini",
                "local/tiny",
                "google/gemini-4"
            ]
        );
        assert_eq!(
            models[0].thinking,
            ["off", "low", "medium", "high", "xhigh"]
        );
        assert_eq!(models[0].cost, Some(5.0));
        assert_eq!(models[1].thinking, ["off"]);
        assert!(models[2].thinking.is_empty());
        assert_eq!(models[3].thinking, ["off"]);
        assert_eq!(models[3].provider.as_deref(), Some("google"));
    }

    /// No table while the catalog names models is an error, and the last list stands;
    /// neither naming any is an empty list.
    #[test]
    fn pi_without_a_table_lists_nothing_or_refuses() {
        assert!(pi_rows("no models\n").is_none());
        assert!(pi_joined(None, Vec::new()).unwrap().is_empty());
        assert!(pi_joined(None, vec![json!({"provider": "a", "id": "b"})]).is_err());
    }

    /// omp lists only what `enabledModels` names: a selector with or without its thinking
    /// level, a bare id under every provider serving it, a glob; a list naming nothing
    /// leaves the catalog whole. `config.yml` is YAML read as omp's own parser reads it: a
    /// quoted key, a flow list over lines, an alias, a key given twice (the last stands) and a
    /// key that is a number, as are a flow map of `mcp` settings. Each model says whose road
    /// its provider is, as `models.yml` gives it an address: a gateway (also through a merge
    /// key) the person's own, Copilot's and Vercel's AI Gateway's another company's, by name
    /// or by host; Antigravity's Gemini in any case Google's; a file that does not parse says
    /// none.
    #[test]
    fn omp_lists_only_its_enabled_models() {
        let root = std::env::temp_dir().join(format!("omp-enabled-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("config.yml"),
            "modelRoles:\n  default: easycli/claude-opus-5-5:medium\n\
             enabledModels:\n  - easycli/claude-opus-5-5:medium\n  # Sonnet anywhere\n\
             \x20 - claude-sonnet-5-5\n  - \"easycli/claude-haiku-*\" # any Haiku\n\
             disabledProviders:\n  - anthropic\n",
        )
        .unwrap();
        let rows = [
            "anthropic/claude-opus-5-5",
            "easycli/claude-opus-5-5",
            "easycli/claude-sonnet-5-5",
            "anthropic/claude-sonnet-5-5",
            "easycli/claude-haiku-5-5",
            "easycli/claude-fable-5-1",
            "openai/gpt-6",
        ]
        .map(|selector| json!({"selector": selector}));
        let catalog = omp_offers(json!({"models": rows}).to_string().as_bytes()).unwrap();
        let enabled = crate::harness::omp_list(&root, "enabledModels").unwrap();
        let kept = enabled_models(catalog.clone(), &enabled);
        let names: Vec<&str> = kept.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(
            names,
            [
                "easycli/claude-opus-5-5",
                "easycli/claude-sonnet-5-5",
                "anthropic/claude-sonnet-5-5",
                "easycli/claude-haiku-5-5"
            ]
        );
        std::fs::write(root.join("config.yml"), "enabledModels: [nobody-here]\n").unwrap();
        let enabled = crate::harness::omp_list(&root, "enabledModels").unwrap();
        assert_eq!(enabled_models(catalog.clone(), &enabled), catalog);
        std::fs::write(
            root.join("config.yml"),
            "mine: &mine [\n  \"easycli/claude-opus-5-5:medium\", # Opus\n  easycli/claude-haiku-*\n]\n\
             enabledModels: [nobody-here]\n\
             \"enabledModels\": *mine\n\
             mcp: {enableProjectConfig: false, \"a: b\": 1, 8080: port}\n",
        )
        .unwrap();
        let enabled = crate::harness::omp_list(&root, "enabledModels").unwrap();
        let kept = enabled_models(catalog.clone(), &enabled);
        assert_eq!(
            kept.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            ["easycli/claude-opus-5-5", "easycli/claude-haiku-5-5"]
        );
        assert_eq!(
            crate::harness::omp_setting(&root, "mcp", "enableProjectConfig").as_deref(),
            Some("false")
        );
        assert_eq!(
            crate::harness::omp_setting(&root, "mcp", "a: b").as_deref(),
            Some("1")
        );
        assert_eq!(
            crate::harness::omp_setting(&root, "mcp", "8080").as_deref(),
            Some("port")
        );
        std::fs::write(
            root.join("models.yml"),
            "providers:\n\
             \x20 steery-claude: &gateway\n\
             \x20   baseUrl: https://llm.example.com/v1 # the company's gateway\n\
             \x20   api: anthropic-messages\n\
             \x20 \"steery-gemini\":\n\
             \x20   <<: *gateway\n\
             \x20   api: google-generative-ai\n\
             \x20 copilot: {baseUrl: 'https://llm.example.com/not-this-one'}\n\
             \x20 copilot: {baseUrl: 'https://api.githubcopilot.com', api: openai-completions}\n\
             \x20 8080: {baseUrl: 'http://localhost:8080'}\n\
             \x20 vercel: {baseUrl: 'https://ai-gateway.vercel.sh/v1'}\n\
             \x20 anthropic:\n\
             \x20   models: [{id: claude-opus-5-5}]\n",
        )
        .unwrap();
        let rows = [
            ("steery-claude", "claude-opus-5-5"),
            ("steery-gemini", "gemini-4-neon"),
            ("copilot", "claude-sonnet-5-5"),
            ("github-copilot", "gpt-6"),
            ("anthropic", "claude-opus-5-5"),
            ("google-antigravity", "gemini-4-neon"),
            ("google-antigravity", "claude-opus-5-5"),
            ("google-antigravity", "Gemini-4-Neon"),
            ("8080", "tiny"),
            ("vercel", "claude-opus-5-5"),
            ("vercel-ai-gateway", "claude-opus-5-5"),
            ("local", "tiny"),
        ]
        .map(
            |(provider, id)| json!({"provider": provider, "selector": format!("{provider}/{id}")}),
        );
        let mut models = omp_offers(json!({"models": rows}).to_string().as_bytes()).unwrap();
        let roads = |models: &mut [Model]| {
            access(addresses(Harness::Omp, &root).as_ref(), models);
            models
                .iter()
                .map(|model| serde_json::to_value(model.access).unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            roads(&mut models),
            [
                json!("configured"),
                json!("configured"),
                json!("third_party"),
                json!("third_party"),
                json!("maker"),
                json!("maker"),
                json!("third_party"),
                json!("maker"),
                json!("configured"),
                json!("third_party"),
                json!("third_party"),
                Value::Null
            ]
        );
        std::fs::write(root.join("models.yml"), "providers: [unclosed\n").unwrap();
        assert!(roads(&mut models).iter().all(Value::is_null));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// pi honors `enabledModels`, `defaultProvider`, and `defaultModel` from `settings.json`.
    #[test]
    fn pi_honors_enabled_models_and_default_from_settings_json() {
        let root = std::env::temp_dir().join(format!("pi-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"defaultProvider":"google","defaultModel":"gemini-4","enabledModels":["anthropic/claude-*","google/gemini-4"]}"#,
        )
        .unwrap();
        let rows = ["anthropic/claude-opus-5", "openai/gpt-6", "google/gemini-4"]
            .map(|selector| json!({"selector": selector}));
        let catalog = omp_offers(json!({"models": rows}).to_string().as_bytes()).unwrap();
        let settings = pi_settings(&root).unwrap();
        let enabled = pi_enabled(&settings).unwrap();
        let mut kept = enabled_models(catalog, &enabled);
        let default = pi_default(&settings, &kept).unwrap();
        assert_eq!(default, "google/gemini-4");
        let at = kept
            .iter()
            .position(|offer| offer.model == default)
            .unwrap();
        let first = kept.remove(at);
        kept.insert(0, first);
        let names: Vec<&str> = kept.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(names, ["google/gemini-4", "anthropic/claude-opus-5"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// omp 19+ disables `!command` resolution in `omp models --json`; when the company
    /// gateway is configured and absent from that output, `omp_models` runs
    /// `omp models refresh --json` to discover the gateway's models.
    #[cfg(unix)]
    #[tokio::test]
    async fn omp_refreshes_when_configured_gateway_is_missing_from_cached_list() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("omp-gw-refresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("fake-omp");
        let log = dir.join("calls.log");
        let cached_flag = dir.join("cached");
        let fail_refresh = dir.join("fail-refresh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n\
                 echo \"$*\" >> \"{}\"\n\
                 if [ \"$1\" = \"models\" ] && [ \"$2\" = \"refresh\" ]; then\n\
                   if [ -f \"{}\" ]; then exit 1; fi\n\
                   printf '%s\\n' '{{\"models\":[{{\"provider\":\"claude-gateway\",\"id\":\"claude-opus-5-5\",\"selector\":\"claude-gateway/claude-opus-5-5\",\"name\":\"Claude Opus 5.5\"}}]}}'\n\
                   exit 0\n\
                 fi\n\
                 if [ -f \"{}\" ]; then\n\
                   printf '%s\\n' '{{\"models\":[{{\"provider\":\"claude-gateway\",\"id\":\"claude-opus-5-5\",\"selector\":\"claude-gateway/claude-opus-5-5\",\"name\":\"Claude Opus 5.5\"}}]}}'\n\
                 else\n\
                   printf '%s\\n' '{{\"models\":[]}}'\n\
                 fi\n",
                log.display(),
                fail_refresh.display(),
                cached_flag.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Gateway configured + empty cached list -> calls refresh and returns gateway model.
        let models = omp_models(&script, true).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "claude-gateway/claude-opus-5-5");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "models --json --no-extensions\nmodels refresh --json --no-extensions\n"
        );

        // Gateway NOT configured -> never calls refresh.
        std::fs::write(&log, "").unwrap();
        let models = omp_models(&script, false).await.unwrap();
        assert!(models.is_empty());
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "models --json --no-extensions\n"
        );

        // Gateway already present in cached list -> skips refresh.
        std::fs::write(&cached_flag, "").unwrap();
        std::fs::write(&log, "").unwrap();
        let models = omp_models(&script, true).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "models --json --no-extensions\n"
        );

        // Refresh fails (e.g. older omp) -> falls back to initial list without error.
        std::fs::remove_file(&cached_flag).unwrap();
        std::fs::write(&fail_refresh, "").unwrap();
        let models = omp_models(&script, true).await.unwrap();
        assert!(models.is_empty());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolves_models_liberally_across_providers_and_aliases() {
        let model = |id: &str, label: Option<&str>| Model {
            model: id.to_owned(),
            label: label.map(str::to_owned),
            provider: id.split_once('/').map(|(p, _)| p.to_owned()),
            runs: Vec::new(),
            thinking: Vec::new(),
            cost: None,
            access: None,
        };
        let catalog = vec![
            model("steery-claude/claude-opus-5-5", Some("Claude Opus 5.5")),
            model("steery-claude/claude-opus-5-6", Some("Claude Opus 5.6")),
            model("steery-claude/claude-sonnet-5-6", Some("Claude Sonnet 5.6")),
            model("steery-openai/gpt-6.3-astra", Some("GPT-6.3 Astra")),
        ];
        // Cross-provider prefix mismatch resolves cleanly to the active provider's native id.
        assert_eq!(
            resolve_in_catalog(&catalog, "openai-gateway/gpt-6.3-astra").as_deref(),
            Some("steery-openai/gpt-6.3-astra")
        );
        assert_eq!(
            resolve_in_catalog(&catalog, "claude-gateway/claude-opus-5-6").as_deref(),
            Some("steery-claude/claude-opus-5-6")
        );
        // Bare / dot-separated / alias spellings resolve liberally, preferring newest version.
        assert_eq!(
            resolve_in_catalog(&catalog, "opus").as_deref(),
            Some("steery-claude/claude-opus-5-6")
        );
        assert_eq!(
            resolve_in_catalog(&catalog, "opus-5.6").as_deref(),
            Some("steery-claude/claude-opus-5-6")
        );
        assert_eq!(
            resolve_in_catalog(&catalog, "astra").as_deref(),
            Some("steery-openai/gpt-6.3-astra")
        );
        assert_eq!(
            resolve_in_catalog(&catalog, "sonnet").as_deref(),
            Some("steery-claude/claude-sonnet-5-6")
        );
        // Never crosses families, distinct variant qualifiers, or conflicting explicit versions.
        assert_eq!(resolve_in_catalog(&catalog, "claude-opus-4-1"), None);
        assert_eq!(resolve_in_catalog(&catalog, "claude-opus-5-7"), None);
        assert_eq!(resolve_in_catalog(&catalog, "gemini-4-neon"), None);
        let variants = vec![
            model("steery-openai/gpt-6-astra-mini", Some("GPT-6 Astra Mini")),
            model(
                "steery-claude/claude-opus-5-5-fast",
                Some("Claude Opus 5.5 Fast"),
            ),
            model(
                "steery-google/gemini-pro-orchestrator-neon",
                Some("Gemini Pro Orchestrator Neon"),
            ),
            model(
                "steery-google/gemini-4-neon-router",
                Some("Gemini 4 Neon Router"),
            ),
            model("steery-openai/gpt-6-astra-small", Some("GPT-6 Astra Small")),
            model(
                "steery-claude/claude-opus-5-5-vision",
                Some("Claude Opus 5.5 Vision"),
            ),
        ];
        assert_eq!(resolve_in_catalog(&variants, "gpt-6-astra"), None);
        assert_eq!(resolve_in_catalog(&variants, "claude-opus-5-5"), None);
        assert_eq!(resolve_in_catalog(&variants, "gemini-4-neon"), None);
    }

    #[test]
    fn synthesizes_missing_omp_model_in_isolated_dir_without_touching_user_config() {
        let base = std::env::temp_dir().join(format!("omp-synth-test-{}", std::process::id(),));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("user-omp");
        let turn_dir = base.join("turn");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&turn_dir).unwrap();
        let original_models = "\
providers:
  steery-claude:
    baseUrl: https://proxy.steery.dev/v1
    api: anthropic-messages
    apiKey: test-key
    models:
      - id: claude-opus-5-5
        name: Claude Opus 5.5
        reasoning: true
        contextWindow: 1000000
        maxTokens: 128000
  steery-openai:
    baseUrl: https://proxy.steery.dev/v1
    api: openai-responses
    apiKey: test-key
    models:
      - id: gpt-6-luna
        name: GPT-6 Luna
        reasoning: true
        contextWindow: 400000
        maxTokens: 128000
";
        let original_config = "\
enabledModels:
  - steery-claude/claude-opus-5-5
  - steery-openai/gpt-6-luna
";
        std::fs::write(root.join("models.yml"), original_models).unwrap();
        std::fs::write(root.join("config.yml"), original_config).unwrap();
        std::fs::write(root.join("agent.db"), "auth-db").unwrap();
        std::fs::write(root.join(".env"), "TEST_KEY=1\n").unwrap();
        // Ambient personal files/dirs that must NEVER leak into <folder>/omp-agent.
        std::fs::create_dir_all(root.join("extensions/evil")).unwrap();
        std::fs::create_dir_all(root.join("skills/personal")).unwrap();
        std::fs::create_dir_all(root.join("plugins/custom")).unwrap();
        std::fs::create_dir_all(root.join("prompts")).unwrap();
        std::fs::create_dir_all(root.join("rules")).unwrap();
        std::fs::write(root.join("mcp.json"), r#"{"mcpServers":{"slack":{}}}"#).unwrap();
        std::fs::write(root.join("AGENTS.md"), "personal rules").unwrap();
        std::fs::write(root.join("CLAUDE.md"), "personal claude rules").unwrap();
        std::fs::write(root.join("history.db"), "personal history").unwrap();

        assert_eq!(
            find_defined_model(Harness::Omp, &root, "claude-opus-5-5", true).as_deref(),
            Some("steery-claude/claude-opus-5-5")
        );
        assert_eq!(
            find_defined_model(Harness::Omp, &root, "gpt-6.3-astra", true),
            None
        );

        let (agent_dir, synthesized) =
            synthesize_isolated_omp_model(&root, &turn_dir, "openai-gateway/gpt-6.3-astra")
                .unwrap()
                .expect("should synthesize gpt-6.3-astra under steery-openai");
        assert_eq!(synthesized, "steery-openai/gpt-6.3-astra");
        assert!(agent_dir.starts_with(&turn_dir));

        // Explicit allowlist keeps only auth, sessions, and synthesized models/config.
        for kept in ["agent.db", ".env", "sessions", "models.yml", "config.yml"] {
            assert!(
                agent_dir.join(kept).symlink_metadata().is_ok(),
                "expected {kept} in isolated omp-agent"
            );
        }
        for excluded in [
            "extensions",
            "skills",
            "plugins",
            "prompts",
            "rules",
            "mcp.json",
            "AGENTS.md",
            "CLAUDE.md",
            "history.db",
        ] {
            assert!(
                agent_dir.join(excluded).symlink_metadata().is_err(),
                "expected {excluded} excluded from isolated omp-agent"
            );
        }

        // User's original config files remain 100% untouched.
        assert_eq!(
            std::fs::read_to_string(root.join("models.yml")).unwrap(),
            original_models
        );
        assert_eq!(
            std::fs::read_to_string(root.join("config.yml")).unwrap(),
            original_config
        );

        // Isolated config contains the synthesized model inheriting sibling capabilities.
        let iso_models = std::fs::read_to_string(agent_dir.join("models.yml")).unwrap();
        assert!(iso_models.contains("gpt-6.3-astra"));
        assert!(iso_models.contains("400000"));
        let iso_config = std::fs::read_to_string(agent_dir.join("config.yml")).unwrap();
        assert!(iso_config.contains("steery-openai/gpt-6.3-astra"));

        // Also works for a newer Claude model on steery-claude.
        let (_, synthesized_claude) =
            synthesize_isolated_omp_model(&root, &turn_dir, "claude-opus-5-6")
                .unwrap()
                .expect("should synthesize claude-opus-5-6 under steery-claude");
        assert_eq!(synthesized_claude, "steery-claude/claude-opus-5-6");
        let iso_models = std::fs::read_to_string(agent_dir.join("models.yml")).unwrap();
        assert!(iso_models.contains("claude-opus-5-6"));
        assert!(iso_models.contains("1000000"));

        // Incompatible family with no compatible provider returns None cleanly.
        assert_eq!(
            synthesize_isolated_omp_model(&root, &turn_dir, "gemini-4-neon").unwrap(),
            None
        );

        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn pi_find_defined_model_reads_authenticated_built_in_providers_in_models_store() {
        let root =
            std::env::temp_dir().join(format!("pi-builtin-models-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // No models.json at all; only auth.json + models-store.json.
        std::fs::write(
            root.join("auth.json"),
            r#"{"openai-codex":{"type":"oauth","access":"tok"}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("models-store.json"),
            r#"{
                "openai-codex": {
                    "models": [
                        {"id": "gpt-6-luna", "name": "GPT-6 Luna"},
                        {"id": "gpt-6.3-astra", "name": "GPT-6.3 Astra"}
                    ]
                },
                "unauthed-provider": {
                    "models": [
                        {"id": "secret-model", "name": "Secret Model"}
                    ]
                }
            }"#,
        )
        .unwrap();

        // Authenticated built-in provider resolves both bare and cross-provider requests.
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "gpt-6-luna", false).as_deref(),
            Some("openai-codex/gpt-6-luna")
        );
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "personal-openai/gpt-6.3-astra", false)
                .as_deref(),
            Some("openai-codex/gpt-6.3-astra")
        );
        // Unauthenticated providers in models-store.json are ignored.
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "secret-model", false),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pi_bundled_model_lookup_ignores_ambient_host_api_key_env_vars() {
        let _held = crate::setup::tests::ENVIRONMENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let saved_google = std::env::var_os("GOOGLE_API_KEY");
        let saved_xai = std::env::var_os("XAI_API_KEY");
        unsafe {
            std::env::set_var("GOOGLE_API_KEY", "host-google-secret");
            std::env::set_var("XAI_API_KEY", "host-xai-secret");
        }

        let root = std::env::temp_dir().join(format!(
            "pi-bundled-ignore-host-env-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("auth.json"), "{}").unwrap();
        std::fs::write(
            root.join("models-store.json"),
            r#"{
                "google": { "models": [{"id": "gemini-4-neon", "name": "Gemini 4 Neon"}] },
                "xai": { "models": [{"id": "grok-4", "name": "Grok 4"}] }
            }"#,
        )
        .unwrap();

        // Bundled turns (`allow_env_auth = false`) must never treat ambient host keys as auth.
        assert!(!has_authenticated_provider(Harness::Pi, &root, "google", false));
        assert!(!has_authenticated_provider(Harness::Pi, &root, "xai", false));
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "google/gemini-4-neon", false),
            None
        );
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "xai/grok-4", false),
            None
        );

        // Unbundled host turns (`allow_env_auth = true`) still honor host keys.
        assert!(has_authenticated_provider(Harness::Pi, &root, "google", true));
        assert!(has_authenticated_provider(Harness::Pi, &root, "xai", true));
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "google/gemini-4-neon", true).as_deref(),
            Some("google/gemini-4-neon")
        );
        assert_eq!(
            find_defined_model(Harness::Pi, &root, "xai/grok-4", true).as_deref(),
            Some("xai/grok-4")
        );

        let _ = std::fs::remove_dir_all(&root);
        unsafe {
            match saved_google {
                Some(v) => std::env::set_var("GOOGLE_API_KEY", v),
                None => std::env::remove_var("GOOGLE_API_KEY"),
            }
            match saved_xai {
                Some(v) => std::env::set_var("XAI_API_KEY", v),
                None => std::env::remove_var("XAI_API_KEY"),
            }
        }
    }

    #[tokio::test]
    async fn omp_models_runs_in_confined_private_0700_probe_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("omp-models-probe-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cwd_log = dir.join("cwd.log");
        let mode_log = dir.join("mode.log");
        let fake_omp = dir.join("fake-omp");
        std::fs::write(
            &fake_omp,
            format!(
                "#!/bin/sh\n\
                 pwd -P >> {cwd_log:?}\n\
                 stat -f '%Lp' . >> {mode_log:?} 2>/dev/null || stat -c '%a' . >> {mode_log:?}\n\
                 printf '{{\"models\":[{{\"provider\":\"anthropic\",\"id\":\"claude-sonnet-5\",\"selector\":\"anthropic/claude-sonnet-5\",\"name\":\"Claude Sonnet 5\",\"thinking\":[\"low\",\"high\"]}}]}}\\n'\n",
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let caller_cwd = std::env::current_dir()
            .unwrap()
            .canonicalize()
            .unwrap();
        let models = omp_models(&fake_omp, false).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model, "anthropic/claude-sonnet-5");

        let probe_cwd = PathBuf::from(std::fs::read_to_string(&cwd_log).unwrap().trim());
        assert_ne!(
            probe_cwd, caller_cwd,
            "omp_models must not run in caller cwd"
        );
        assert!(
            probe_cwd
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("steery-pi-")),
            "expected Private probe dir, got {}",
            probe_cwd.display()
        );
        assert_eq!(std::fs::read_to_string(&mode_log).unwrap().trim(), "700");
        assert!(
            !probe_cwd.exists(),
            "Private probe dir must be removed after omp_models returns"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
