//! `models`: what `gemini models list -o json` lists, the default first, and whether Gemini
//! has what its sign-in needs.
//!
//! Gemini CLI 0.67 prints, exit 0 signed in or not, a JSON array:
//!
//! ```json
//! [{"modelId": "auto", "id": "auto", "name": "Auto", "displayName": "Auto",
//!   "description": "Let Gemini CLI decide…", "contextLimits": {"inputTokens": 1048576}}]
//! ```
//!
//! It says nothing of its sign-in, so the driver tells that from what Gemini reads before it
//! signs in (`cli/src/config/auth.ts`, `core/src/core/contentGenerator.ts`): the auth type in
//! `security.auth.selectedType`, else the one the environment picks, and that type's key or
//! credentials. Gemini can keep a key or a Google sign-in in the macOS Keychain, which no
//! driver reads without a prompt: where only the Keychain can tell, the answer is none.

use std::path::Path;

use serde_json::Value;
use steery_driver_common::program::{PROBE, helper};
use steery_sdk::wire::harness::{Access, Model, Models};
use steery_sdk::Error;

use super::mcp::{last, settings, system};

/// `models` for Gemini in its root `root`: `no-binary` where Gemini is not here, refused
/// with why where `gemini models list` gave no list. Each model says whose road its auth type
/// is ([`access`]), as the environment and the user's own `.env` file give it ([`user_env`]).
pub async fn list(root: &Path) -> Result<Models, Error> {
    let binary = super::binary()
        .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "gemini is not installed here"))?;
    let out = printed(&binary, root)
        .await
        .map_err(|why| steery_driver_common::outcome::unclassified(why))?;
    let (system, defaults) = system();
    let scopes = [
        settings(&defaults),
        settings(&root.join("settings.json")),
        settings(&system),
    ];
    let scopes: Vec<&Value> = scopes.iter().collect();
    let mut models = models(&out).map_err(|why| steery_driver_common::outcome::unclassified(why))?;
    // The model the settings name is Gemini's default; else the first it lists, `auto`.
    if let Some(chosen) = last(&scopes, "/model/name").and_then(Value::as_str)
        && let Some(at) = models.iter().position(|model| model.model == chosen)
    {
        let model = models.remove(at);
        models.insert(0, model);
    }
    let process = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let home = root.parent().unwrap_or(root);
    let user = user_env(home, trust(&scopes, &process));
    let env = |name: &str| process(name).or_else(|| user.vars.get(name).cloned());
    let auth = auth(
        last(&scopes, "/security/auth/selectedType").and_then(Value::as_str),
        &env,
    );
    let access = match user.unsure.iter().any(|&name| process(name).is_none()) {
        true => None,
        false => access(auth, &env),
    };
    for model in &mut models {
        model.access = access;
    }
    Ok(Models {
        models,
        unlisted: None,
        watch: vec![
            defaults,
            root.join("settings.json"),
            system,
            root.join("oauth_creds.json"),
            root.join(".env"),
            home.join(".env"),
        ],
        signed_in: signed_in(auth, &env, root.join("oauth_creds.json").is_file()),
        signed_in_at: None,
    })
}

/// `gemini models list -o json`, its home the parent of `root`, within [`PROBE`]: what it
/// printed, or why it gave nothing.
async fn printed(binary: &Path, root: &Path) -> Result<String, String> {
    let mut command = helper(binary);
    command
        .args(["models", "list", "-o", "json"])
        .stdout(steery_sdk::start::Stdio::piped());
    if let Some(home) = root.parent() {
        command.env("GEMINI_CLI_HOME", home);
    }
    let output = tokio::time::timeout(PROBE, command.output_async())
        .await
        .map_err(|_| {
            format!(
                "gemini models list did not answer within {} s",
                PROBE.as_secs()
            )
        })?
        .map_err(|e| format!("gemini models list did not start: {e}"))?;
    if !output.status.success() {
        return Err(format!("gemini models list exited with {}", output.status));
    }
    String::from_utf8(output.stdout).map_err(|_| "gemini models list printed no text".to_owned())
}

/// The models of the printed array, in its order, each by its `modelId` (else `id`) and
/// `displayName` (else `name`).
fn models(out: &str) -> Result<Vec<Model>, String> {
    let listed: Vec<Value> = serde_json::from_str(out.trim())
        .map_err(|e| format!("gemini models list printed no JSON array: {e}"))?;
    Ok(listed
        .iter()
        .filter_map(|entry| {
            let text = |key: &str| {
                entry
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            };
            Some(Model {
                provider: None,
                model: text("modelId").or_else(|| text("id"))?.to_owned(),
                label: text("displayName")
                    .or_else(|| text("name"))
                    .map(str::to_owned),
                thinking: Vec::new(),
                cost: None,
                runs: Vec::new(),
                access: None,
            })
        })
        .collect())
}

/// The auth type Gemini signs in with: `selected` from the settings, else the type the
/// environment `env` picks, in Gemini's order (`getAuthTypeFromEnv`, gemini-cli
/// `core/src/core/contentGenerator.ts`); none where neither picks one.
fn auth<'a>(selected: Option<&'a str>, env: &dyn Fn(&str) -> Option<String>) -> Option<&'a str> {
    let on = |name: &str| env(name).as_deref() == Some("true");
    selected.or_else(|| {
        if on("GOOGLE_GENAI_USE_GCA") {
            Some("oauth-personal")
        } else if on("GOOGLE_GENAI_USE_VERTEXAI") {
            Some("vertex-ai")
        } else if env(GEMINI_BASE_URL).is_some() {
            Some("gateway")
        } else if env("GEMINI_API_KEY").is_some() {
            Some("gemini-api-key")
        } else if on("CLOUD_SHELL") || on("GEMINI_CLI_USE_COMPUTE_ADC") {
            Some("compute-default-credentials")
        } else {
            None
        }
    })
}

/// The variable that gives Gemini's API, a gateway included, another address.
const GEMINI_BASE_URL: &str = "GOOGLE_GEMINI_BASE_URL";
/// The variable that gives Vertex AI another address.
const VERTEX_BASE_URL: &str = "GOOGLE_VERTEX_BASE_URL";

/// Whose road Gemini reaches its models, every one Google's, by with the auth type `auth`.
/// A Gemini API key, Vertex AI and a gateway go to the address the environment `env` gives
/// ([`GEMINI_BASE_URL`], for Vertex AI [`VERTEX_BASE_URL`]) where it gives one, whose that
/// is ([`steery_driver_common::access::at`]); else Google's own, as a Google sign-in, Cloud
/// Shell and the machine's Google Cloud credentials always are. None for a gateway with no
/// address, any other type, and where none is picked.
fn access(auth: Option<&str>, env: &dyn Fn(&str) -> Option<String>) -> Option<Access> {
    let address = |name: &str| env(name).map(|url| steery_driver_common::access::at(&url, true));
    match auth? {
        "gemini-api-key" => address(GEMINI_BASE_URL).unwrap_or(Some(Access::Maker)),
        "vertex-ai" => address(VERTEX_BASE_URL).unwrap_or(Some(Access::Maker)),
        "gateway" => address(GEMINI_BASE_URL).flatten(),
        "oauth-personal" | "cloud-shell" | "compute-default-credentials" => Some(Access::Maker),
        _ => None,
    }
}

/// Whether Gemini trusts the folder it runs in, where that is the same in every folder:
/// `GEMINI_RESTRICTED_MODE` or `GEMINI_CLI_TRUST_WORKSPACE` in the environment `env`, else
/// folder trust turned off in the settings `scopes` (on by default). None where it trusts
/// each folder as the person said for that folder (gemini-cli `core/src/utils/trust.ts`).
fn trust(scopes: &[&Value], env: &dyn Fn(&str) -> Option<String>) -> Option<bool> {
    let is = |name: &str, value: &str| env(name).as_deref() == Some(value);
    if is("GEMINI_RESTRICTED_MODE", "true") || is("GEMINI_CLI_TRUST_WORKSPACE", "false") {
        Some(false)
    } else if is("GEMINI_CLI_TRUST_WORKSPACE", "true")
        || last(scopes, "/security/folderTrust/enabled") == Some(&Value::Bool(false))
    {
        Some(true)
    } else {
        None
    }
}

/// The variables Gemini takes from a `.env` file of its user, below its environment.
struct UserEnv {
    vars: std::collections::BTreeMap<String, String>,
    /// The base URL variables that a trusted folder takes from the user's file and an
    /// untrusted one does not: where trust is per folder, whose road the models are on hangs
    /// on the folder.
    unsure: Vec<&'static str>,
}

/// The variables of the user's own `.env` file in Gemini's home `home`, as gemini-cli
/// (`cli/src/config/settings.ts`, `findEnvFile` and `loadEnvironment`) loads them: a trusted
/// folder takes the first of `.gemini/.env` and `.env` whole; an untrusted one takes `.env`
/// alone, and from it only the keys of [`UNTRUSTED`]. Gemini parses the file with Node's
/// `dotenv`; `dotenvy` reads the same lines.
///
/// gemini-cli takes one file: the first it finds walking up from the session's folder to
/// the root, the user's own last. A model list belongs to the machine, not to any folder, so
/// only the user's own file counts here; a folder with a `.env` of its own reads its own.
fn user_env(home: &Path, trust: Option<bool>) -> UserEnv {
    let read = |path: &Path| -> Option<std::collections::BTreeMap<String, String>> {
        Some(dotenvy::from_path_iter(path).ok()?.filter_map(Result::ok).collect())
    };
    let trusted = || {
        [home.join(".gemini/.env"), home.join(".env")]
            .iter()
            .find_map(|path| read(path))
            .unwrap_or_default()
    };
    let untrusted = || {
        let mut vars = read(&home.join(".env")).unwrap_or_default();
        vars.retain(|name, _| UNTRUSTED.contains(&name.as_str()));
        vars
    };
    match trust {
        Some(true) => UserEnv {
            vars: trusted(),
            unsure: Vec::new(),
        },
        Some(false) => UserEnv {
            vars: untrusted(),
            unsure: Vec::new(),
        },
        None => {
            let given = trusted();
            UserEnv {
                vars: untrusted(),
                unsure: [GEMINI_BASE_URL, VERTEX_BASE_URL]
                    .into_iter()
                    .filter(|name| given.contains_key(*name))
                    .collect(),
            }
        }
    }
}

/// The keys an untrusted folder takes from a `.env` file (`AUTH_ENV_VAR_WHITELIST`).
const UNTRUSTED: [&str; 5] = [
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_PROJECT_ID",
    "GOOGLE_CLOUD_LOCATION",
];

/// Whether Gemini has what its auth type `auth` needs, as the environment `env` holds it;
/// `oauth` says whether `oauth_creds.json` is there.
fn signed_in(
    auth: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    oauth: bool,
) -> Option<bool> {
    match auth {
        // Gemini asks which way to sign in before it runs anything.
        None => Some(false),
        // A Google sign-in kept outside the file lives in the Keychain.
        Some("oauth-personal") => oauth.then_some(true),
        // A key kept outside the environment lives in the Keychain.
        Some("gemini-api-key") => env("GEMINI_API_KEY").is_some().then_some(true),
        Some("vertex-ai") => Some(
            env("GOOGLE_API_KEY").is_some()
                || env("GOOGLE_CLOUD_PROJECT").is_some() && env("GOOGLE_CLOUD_LOCATION").is_some(),
        ),
        // Cloud Shell, application default credentials, a gateway: the machine's own
        // credentials, which the driver does not read.
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Run only where `gemini` and the corpus home are here, with `PATH` and `HOME` as the
    /// test's environment gives them (`PATH=/tmp/gem/prefix/bin:$PATH HOME=/tmp/gem/home`).
    #[tokio::test]
    async fn lists_the_models_signed_out() {
        let home = PathBuf::from("/tmp/gem/home");
        if super::super::binary().is_none() || !home.join(".gemini").is_dir() {
            eprintln!("skipped: no gemini on PATH or no /tmp/gem/home");
            return;
        }
        let root = home.join(".gemini");
        let models = list(&root).await.expect("models");
        let ids: Vec<&str> = models.models.iter().map(|m| m.model.as_str()).collect();
        assert_eq!(ids.len(), 4, "{ids:?}");
        assert_eq!(ids[0], "auto");
        assert_eq!(models.models[0].label.as_deref(), Some("Auto"));
        assert_ne!(models.signed_in, Some(true));
        assert!(models.watch.contains(&root.join("oauth_creds.json")));
    }

    /// Whose road Gemini's models are on, as its auth type and the environment say: Google's
    /// own by default, the address a base URL gives where one is set (a gateway the
    /// person's own, OpenRouter another company's), and none for a gateway with no address.
    #[test]
    fn the_road_follows_the_base_url() {
        let road = |selected: Option<&str>, vars: &[(&str, &str)]| {
            let env = |name: &str| {
                vars.iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| (*value).to_owned())
            };
            serde_json::to_value(access(auth(selected, &env), &env)).unwrap()
        };
        assert_eq!(road(Some("oauth-personal"), &[]), "maker");
        assert_eq!(road(None, &[("GEMINI_API_KEY", "k")]), "maker");
        assert_eq!(
            road(
                None,
                &[("GOOGLE_GEMINI_BASE_URL", "https://llm.example.com/gemini")]
            ),
            "configured"
        );
        assert_eq!(
            road(
                Some("gemini-api-key"),
                &[("GOOGLE_GEMINI_BASE_URL", "https://openrouter.ai/api")]
            ),
            "third_party"
        );
        assert_eq!(
            road(
                Some("vertex-ai"),
                &[("GOOGLE_VERTEX_BASE_URL", "https://us-aiplatform.googleapis.com")]
            ),
            "maker"
        );
        assert_eq!(road(Some("gateway"), &[]), Value::Null);
        assert_eq!(road(None, &[]), Value::Null);
        // The user's own `.env` files, as a trusted, an untrusted and a per-folder trust
        // reads them.
        let home = std::env::temp_dir().join(format!("gemini-env-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".gemini")).unwrap();
        std::fs::write(
            home.join(".gemini/.env"),
            "# the gateway\nGEMINI_API_KEY=k\nexport GOOGLE_GEMINI_BASE_URL=\"https://openrouter.ai/api\" # OpenRouter\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".env"),
            "GEMINI_API_KEY='other'\nGOOGLE_GEMINI_BASE_URL=https://llm.example.com\n",
        )
        .unwrap();
        let from_file = |trust: Option<bool>| {
            let user = user_env(&home, trust);
            let vars: Vec<(&str, &str)> = user
                .vars
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            (road(None, &vars), user.unsure)
        };
        assert_eq!(from_file(Some(true)), (Value::from("third_party"), Vec::new()));
        assert_eq!(from_file(Some(false)), (Value::from("maker"), Vec::new()));
        assert_eq!(
            from_file(None),
            (Value::from("maker"), vec!["GOOGLE_GEMINI_BASE_URL"])
        );
        std::fs::remove_file(home.join(".gemini/.env")).unwrap();
        assert_eq!(from_file(Some(true)), (Value::from("configured"), Vec::new()));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
