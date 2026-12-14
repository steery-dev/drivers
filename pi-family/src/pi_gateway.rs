//! A company's Claude gateway for pi: the custom provider pi reads from its `models.json`.
//!
//! Like omp ([`crate::omp_gateway`]), pi's gateway is a custom provider (`claude-gateway`)
//! rather than overriding built-in `anthropic` or setting `ANTHROPIC_BASE_URL`, so a stored
//! Anthropic login or key is never sent to the gateway.
//!
//! The runtime keeps three variables for pi ([`URL`], [`KEY`], [`HEADER`]) and gives them to
//! the driver and to every turn on every host. The driver fetches the gateway's model ids from
//! `GET <address>/v1/models` and writes `providers["claude-gateway"]` into `models.json`,
//! referencing the key only as `$STEERY_PI_GATEWAY_KEY` (never writing the secret to disk).
//! Outside Steery, when `STEERY_PI_GATEWAY_KEY` is unset, pi treats `$STEERY_PI_GATEWAY_KEY`
//! as unconfigured and hides the gateway models cleanly.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;

use serde_json::{Map, Value, json};
use steery_driver_common::claude::{Accepted, Header};
use steery_driver_common::gateway;

use crate::Harness;

/// The variable that holds the gateway's address.
pub const URL: &str = "STEERY_PI_GATEWAY_URL";
/// The variable that holds the gateway's key. Only pi's process reads it via `$STEERY_PI_GATEWAY_KEY`.
pub const KEY: &str = "STEERY_PI_GATEWAY_KEY";
/// The variable that holds the header of the key, by [`Header::name`].
pub const HEADER: &str = "STEERY_PI_GATEWAY_HEADER";
/// The three, for an `unset`.
pub const VARIABLES: [&str; 3] = [URL, KEY, HEADER];

/// The Anthropic provider's name in `models.json`: pi names its models `claude-gateway/<id>`.
const PROVIDER: &str = "claude-gateway";
/// The OpenAI Responses provider's name in `models.json`: pi names its models `openai-gateway/<id>`.
const OPENAI_PROVIDER: &str = "openai-gateway";
/// The env interpolation written into `models.json` instead of the secret.
const KEY_REF: &str = "$STEERY_PI_GATEWAY_KEY";
/// The `anthropic-version` sent when discovering models from the gateway.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Default context window / output limit for discovered Anthropic gateway models.
const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
const DEFAULT_MAX_TOKENS: u64 = 16_384;
/// Default context window / output limit for discovered OpenAI Responses gateway models.
const OPENAI_CONTEXT_WINDOW: u64 = 272_000;
const OPENAI_MAX_TOKENS: u64 = 128_000;

/// The variables of a `done` for what the gateway took.
pub fn env(accepted: &Accepted) -> BTreeMap<String, String> {
    BTreeMap::from([
        (URL.to_owned(), accepted.address.clone()),
        (KEY.to_owned(), accepted.key.clone()),
        (HEADER.to_owned(), accepted.header.name().to_owned()),
    ])
}

/// The gateway that the driver's own environment names: its address, key, and header.
fn named() -> Option<(String, String, Header)> {
    let value = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let key = value(KEY)?;
    let url = gateway::address(&value(URL)?, "pi").ok()?;
    Some((url, key, Header::named(&value(HEADER)?)?))
}

/// Make `models.json` in pi's agent folder `root` say what the driver's environment says:
/// the gateway's provider where the variables name one, else none. Nothing is done for omp,
/// nor where pi is not installed. Why the file cannot take it, in one line, else.
pub async fn sync(harness: Harness, root: &Path) -> Result<(), String> {
    if harness != Harness::Pi || harness.binary().is_none() {
        return Ok(());
    }
    sync_named(root, named()).await
}

async fn sync_named(root: &Path, wanted: Option<(String, String, Header)>) -> Result<(), String> {
    let Some((url, key, header)) = wanted else {
        return sync_with(root, None);
    };
    let auth = match header {
        Header::Bearer => ("Authorization", format!("Bearer {key}")),
        Header::XApiKey => ("x-api-key", key.clone()),
    };
    let fetched = gateway::catalog(
        &url,
        "/v1/models",
        &[
            (auth.0, auth.1.as_str()),
            ("anthropic-version", ANTHROPIC_VERSION),
        ],
        &key,
    )
    .await;
    let existing_claude = existing_models(root, PROVIDER);
    let existing_openai = existing_models(root, OPENAI_PROVIDER);
    let (claude_models, openai_models) = match fetched {
        Ok(entries) if !entries.is_empty() => gateway::split_models(&entries),
        Ok(_) if !existing_claude.is_empty() || !existing_openai.is_empty() => {
            (existing_claude, existing_openai)
        }
        Ok(_) => return Err("the gateway's /v1/models listed no models".into()),
        Err(_) if !existing_claude.is_empty() || !existing_openai.is_empty() => {
            (existing_claude, existing_openai)
        }
        Err(why) => return Err(why),
    };
    sync_with(root, Some((&url, header, &claude_models, &openai_models)))
}

/// Model ids already stored inside Steery's own `provider` entry in `models.json`,
/// kept as a fallback if `/v1/models` is temporarily unreachable.
fn existing_models(root: &Path, provider: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(root.join("models.json")) else {
        return Vec::new();
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(entry) = doc.pointer(&format!("/providers/{provider}")) else {
        return Vec::new();
    };
    if !is_ours(entry) {
        return Vec::new();
    }
    entry
        .get("models")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `entry` in `models.json` is a gateway provider Steery wrote.
fn is_ours(entry: &Value) -> bool {
    entry.get("apiKey").and_then(Value::as_str) == Some(KEY_REF)
}

fn provider_entry(url: &str, header: Header, models: &[String]) -> Value {
    let rows: Vec<Value> = models
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "reasoning": true,
                "input": ["text", "image"],
                "contextWindow": DEFAULT_CONTEXT_WINDOW,
                "maxTokens": DEFAULT_MAX_TOKENS,
            })
        })
        .collect();
    let mut entry = Map::new();
    entry.insert("baseUrl".into(), Value::String(url.to_owned()));
    entry.insert("api".into(), Value::String("anthropic-messages".into()));
    entry.insert("apiKey".into(), Value::String(KEY_REF.into()));
    if header == Header::Bearer {
        entry.insert("authHeader".into(), Value::Bool(true));
    }
    entry.insert("models".into(), Value::Array(rows));
    Value::Object(entry)
}

fn openai_provider_entry(url: &str, header: Header, models: &[String]) -> Value {
    let rows: Vec<Value> = models
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "reasoning": true,
                "input": ["text", "image"],
                "contextWindow": OPENAI_CONTEXT_WINDOW,
                "maxTokens": OPENAI_MAX_TOKENS,
            })
        })
        .collect();
    let mut entry = Map::new();
    entry.insert("baseUrl".into(), Value::String(format!("{url}/v1")));
    entry.insert("api".into(), Value::String("openai-responses".into()));
    entry.insert("apiKey".into(), Value::String(KEY_REF.into()));
    if header == Header::XApiKey {
        entry.insert("headers".into(), json!({ "X-Api-Key": KEY_REF }));
    }
    entry.insert("models".into(), Value::Array(rows));
    Value::Object(entry)
}

#[derive(Debug, PartialEq, Eq)]
enum Merged {
    Write(String),
    Remove,
}

fn sync_with(
    root: &Path,
    wanted: Option<(&str, Header, &[String], &[String])>,
) -> Result<(), String> {
    let path = root.join("models.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let (claude_entry, openai_entry) = match wanted {
        Some((url, header, claude, openai)) => (
            (!claude.is_empty()).then(|| provider_entry(url, header, claude)),
            (!openai.is_empty()).then(|| openai_provider_entry(url, header, openai)),
        ),
        None => (None, None),
    };
    let Some(merged) = merged_both(text.as_deref(), claude_entry, openai_entry)
        .map_err(|why| format!("{} {why}", path.display()))?
    else {
        return Ok(());
    };
    let fail = |e: std::io::Error| format!("{}: {e}", path.display());
    match merged {
        Merged::Remove => std::fs::remove_file(&path).map_err(fail),
        Merged::Write(text) => {
            std::fs::create_dir_all(root).map_err(fail)?;
            write(&path, &text).map_err(fail)
        }
    }
}

#[cfg(test)]
fn merged(text: Option<&str>, entry: Option<Value>) -> Result<Option<Merged>, String> {
    merged_both(text, entry, None)
}

fn merged_both(
    text: Option<&str>,
    claude: Option<Value>,
    openai: Option<Value>,
) -> Result<Option<Merged>, String> {
    let mut root = match text {
        None => Map::new(),
        Some(raw) => {
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|_| "is not valid JSON; Steery cannot update it".to_owned())?;
            parsed
                .as_object()
                .cloned()
                .ok_or_else(|| "is not a JSON object; Steery cannot update it".to_owned())?
        }
    };
    let providers = match root.get_mut("providers") {
        Some(Value::Object(map)) => map,
        Some(_) => return Err("has a non-object `providers` field".into()),
        None => {
            if claude.is_none() && openai.is_none() {
                return Ok(None);
            }
            root.insert("providers".into(), Value::Object(Map::new()));
            root.get_mut("providers")
                .and_then(Value::as_object_mut)
                .expect("inserted")
        }
    };
    let mut changed = false;
    for (name, desired) in [(PROVIDER, claude), (OPENAI_PROVIDER, openai)] {
        if let Some(existing) = providers.get(name)
            && !is_ours(existing)
        {
            if desired.is_some() {
                return Err(format!("has a provider named {name} of its own"));
            }
            continue;
        }
        match desired {
            Some(next) => {
                if providers.get(name) != Some(&next) {
                    providers.insert(name.into(), next);
                    changed = true;
                }
            }
            None => {
                if providers.remove(name).is_some() {
                    changed = true;
                }
            }
        }
    }
    if !changed {
        return Ok(None);
    }
    let empty_providers = providers.is_empty();
    let only_providers = root.keys().all(|k| k == "providers" || k == "$schema");
    if empty_providers && only_providers {
        return Ok(Some(Merged::Remove));
    }
    let formatted = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| format!("could not format JSON: {e}"))?
        + "\n";
    if text == Some(formatted.as_str()) {
        return Ok(None);
    }
    Ok(Some(Merged::Write(formatted)))
}

fn write(path: &Path, text: &str) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let temp = target.with_extension(format!("steery-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let sent = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| match std::fs::metadata(&target) {
            Ok(old) => std::fs::set_permissions(&temp, old.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&temp, &target));
    if sent.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL_GIVEN: &str = "https://gw.example.com/anthropic";

    fn models() -> Vec<String> {
        vec!["claude-sonnet-4-5".into(), "claude-opus-4-5".into()]
    }

    #[test]
    fn the_key_is_in_the_variable_and_never_in_models_json() {
        let accepted = Accepted {
            address: URL_GIVEN.into(),
            key: "gw-secret-key-0123".into(),
            header: Header::Bearer,
            line: String::new(),
        };
        let env = env(&accepted);
        assert_eq!(env[KEY], "gw-secret-key-0123");
        assert_eq!(env[URL], URL_GIVEN);
        assert_eq!(env[HEADER], "bearer");
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
        assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        for header in [Header::Bearer, Header::XApiKey] {
            let Merged::Write(text) =
                merged(None, Some(provider_entry(URL_GIVEN, header, &models())))
                    .unwrap()
                    .unwrap()
            else {
                panic!("expected write");
            };
            assert!(!text.contains("gw-secret"), "{text}");
            assert!(text.contains(KEY_REF), "{text}");
            let doc: Value = serde_json::from_str(&text).unwrap();
            let entry = doc.pointer("/providers/claude-gateway").unwrap();
            assert_eq!(entry["baseUrl"], URL_GIVEN);
            assert_eq!(entry["api"], "anthropic-messages");
            assert_eq!(entry["apiKey"], KEY_REF);
            assert_eq!(
                entry.get("authHeader").and_then(Value::as_bool),
                (header == Header::Bearer).then_some(true)
            );
            assert_eq!(entry["models"].as_array().unwrap().len(), 2);
        }
    }

    #[test]
    fn preserves_other_providers_and_removes_file_when_alone() {
        let own = r#"{"providers":{"ollama":{"baseUrl":"http://localhost:11434/v1","api":"openai-completions","apiKey":"ollama","models":[{"id":"qwen"}]}}}"#;
        let Merged::Write(with) = merged(
            Some(own),
            Some(provider_entry(URL_GIVEN, Header::Bearer, &models())),
        )
        .unwrap()
        .unwrap() else {
            panic!("expected write");
        };
        let doc: Value = serde_json::from_str(&with).unwrap();
        assert!(doc.pointer("/providers/ollama").is_some());
        assert!(doc.pointer("/providers/claude-gateway").is_some());
        // Second sync is a no-op.
        assert_eq!(
            merged(
                Some(&with),
                Some(provider_entry(URL_GIVEN, Header::Bearer, &models()))
            )
            .unwrap(),
            None
        );
        // Removing leaves ollama intact.
        let Merged::Write(without) = merged(Some(&with), None).unwrap().unwrap() else {
            panic!("expected write");
        };
        let doc: Value = serde_json::from_str(&without).unwrap();
        assert!(doc.pointer("/providers/ollama").is_some());
        assert!(doc.pointer("/providers/claude-gateway").is_none());
        // Alone in the file: removing deletes the file.
        let Merged::Write(alone) = merged(
            None,
            Some(provider_entry(URL_GIVEN, Header::XApiKey, &models())),
        )
        .unwrap()
        .unwrap() else {
            panic!("expected write");
        };
        assert_eq!(merged(Some(&alone), None).unwrap(), Some(Merged::Remove));
    }

    #[test]
    fn refuses_to_overwrite_a_user_owned_claude_gateway_provider() {
        let own = r#"{"providers":{"claude-gateway":{"baseUrl":"https://mine.example.com","api":"anthropic-messages","apiKey":"my-own-key","models":[{"id":"x"}]}}}"#;
        assert!(
            merged(
                Some(own),
                Some(provider_entry(URL_GIVEN, Header::Bearer, &models()))
            )
            .is_err()
        );
        assert_eq!(merged(Some(own), None).unwrap(), None);
    }

    #[tokio::test]
    async fn sync_fetches_models_from_gateway_and_writes_0600_models_json() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n\
                      {\"data\":[{\"id\":\"claude-sonnet-4-5\"},{\"id\":\"claude-opus-4-5\"}]}",
                )
                .unwrap();
        });
        let root = std::env::temp_dir().join(format!("pi-gateway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        sync_named(
            &root,
            Some((address.clone(), "secret-key".into(), Header::Bearer)),
        )
        .await
        .unwrap();
        let path = root.join("models.json");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("claude-sonnet-4-5"), "{text}");
        assert!(!text.contains("secret-key"), "{text}");
        sync_named(&root, None).await.unwrap();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn sync_splits_mixed_anthropic_and_openai_models_into_two_providers() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n\
                      {\"data\":[{\"id\":\"claude-opus-5-5\",\"owned_by\":\"anthropic\"},{\"id\":\"gpt-6.3-astra\",\"owned_by\":\"openai\"},{\"id\":\"gpt-image-2.6\",\"owned_by\":\"openai\"}]}",
                )
                .unwrap();
        });
        let root = std::env::temp_dir().join(format!("pi-gateway-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        sync_named(
            &root,
            Some((address.clone(), "secret-key".into(), Header::Bearer)),
        )
        .await
        .unwrap();
        let doc: Value =
            serde_json::from_str(&std::fs::read_to_string(root.join("models.json")).unwrap())
                .unwrap();
        assert_eq!(
            doc.pointer("/providers/claude-gateway/api").unwrap(),
            "anthropic-messages"
        );
        assert_eq!(
            doc.pointer("/providers/claude-gateway/models/0/id")
                .unwrap(),
            "claude-opus-5-5"
        );
        assert_eq!(
            doc.pointer("/providers/openai-gateway/api").unwrap(),
            "openai-responses"
        );
        assert_eq!(
            doc.pointer("/providers/openai-gateway/baseUrl").unwrap(),
            &Value::String(format!("{address}/v1"))
        );
        assert_eq!(
            doc.pointer("/providers/openai-gateway/models/0/id")
                .unwrap(),
            "gpt-6.3-astra"
        );
        assert_eq!(
            doc.pointer("/providers/openai-gateway/models")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        sync_named(&root, None).await.unwrap();
        assert!(!root.join("models.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
