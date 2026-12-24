//! A company's Claude gateway for omp: the provider that omp reads from its `models.yml`.
//!
//! The gateway is never `ANTHROPIC_BASE_URL`. omp sends a stored Anthropic login (OAuth
//! `sk-ant-oat`) in place of `ANTHROPIC_API_KEY`, so that variable would send the plan
//! token to the gateway, and omp signs the login out when the gateway refuses it. A provider
//! of its own in `models.yml` is no such route: omp 18.22.2 lists its models from
//! `GET <address>/v1/models`, sends the turns to `<address>/v1/messages`, and sends the
//! gateway's key and nothing else, also where a login is stored.
//!
//! The runtime keeps three variables for omp ([`URL`], [`KEY`], [`HEADER`]) and gives them
//! to the driver and to every turn on every host. The driver writes the provider from the
//! address and the header; the key stays in its variable, which the provider names and omp
//! reads. [`sync`] runs before the driver lists omp's models, so the list of the plan that
//! follows a `done` holds the gateway's models, and no sign-in is asked again.
//!
//! omp reads a variable named in `apiKey` or a header as a variable only where it is set,
//! and else sends the name itself as the key. The provider so names the variable as
//! `!printenv NAME`: in an omp that Steery did not start, no variable is set, the command
//! prints nothing, and omp sends no key and offers no gateway model.
//!
//! The provider sits between two comment lines in the person's own `models.yml`. A
//! `models.yml` that the person wrote keeps every other byte; the block goes with the
//! variables.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use steery_driver_common::claude::{self, Accepted, Header};
use steery_driver_common::gateway;

use crate::Harness;

/// The variable that holds the gateway's address.
pub const URL: &str = "STEERY_OMP_GATEWAY_URL";
/// The variable that holds the gateway's key. Only omp's process reads it.
pub const KEY: &str = "STEERY_OMP_GATEWAY_KEY";
/// The variable that holds the header of the key, by [`Header::name`].
pub const HEADER: &str = "STEERY_OMP_GATEWAY_HEADER";
/// The three, for an `unset`.
pub const VARIABLES: [&str; 3] = [URL, KEY, HEADER];

/// The Anthropic provider's name in `models.yml`: omp names its models `claude-gateway/<id>`.
pub(crate) const PROVIDER: &str = "claude-gateway";
/// The OpenAI Responses provider's name in `models.yml`: omp names its models `openai-gateway/<id>`.
pub(crate) const OPENAI_PROVIDER: &str = "openai-gateway";
/// Context window and output limit written for discovered gateway models.
const CLAUDE_CONTEXT_WINDOW: u64 = 1_000_000;
const CLAUDE_MAX_TOKENS: u64 = 128_000;
const OPENAI_CONTEXT_WINDOW: u64 = 272_000;
const OPENAI_MAX_TOKENS: u64 = 128_000;

/// The comment lines around the block that this driver writes and removes.
const BEGIN: &str = "# Steery: your company's Claude gateway. Steery writes and removes the lines up to the end mark.";
const END: &str = "# Steery: end of your company's Claude gateway.";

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
    // The address that the person gave passed this check already; a variable that was set
    // by hand may not, and is no gateway.
    let url = gateway::address(&value(URL)?, "omp").ok()?;
    Some((url, key, Header::named(&value(HEADER)?)?))
}

/// Whether the driver's environment names a valid company gateway.
pub(crate) fn is_configured() -> bool {
    named().is_some()
}

/// Make `models.yml` in omp's agent folder `root` say what the driver's environment says:
/// the gateway's providers where the variables name one, else none. Nothing is done for pi,
/// nor where omp is not installed. Why the file cannot take it, in one line, else.
pub async fn sync(harness: Harness, root: &Path) -> Result<(), String> {
    if harness != Harness::Omp || harness.binary().is_none() {
        return Ok(());
    }
    sync_named(root, named()).await
}

async fn sync_named(root: &Path, wanted: Option<(String, String, Header)>) -> Result<(), String> {
    let Some((url, key, header)) = wanted else {
        return sync_with(root, None);
    };
    let (claude_models, openai_models) = match claude::gateway_models(&url, &key, header).await {
        Ok(entries) => gateway::split_models(&entries),
        Err(_) => (
            existing_models(root, PROVIDER),
            existing_models(root, OPENAI_PROVIDER),
        ),
    };
    sync_with(root, Some((&url, header, &claude_models, &openai_models)))
}

/// Model ids already written inside Steery's managed block under `provider`, kept when
/// `/v1/models` is temporarily unreachable.
fn existing_models(root: &Path, provider: &str) -> Vec<String> {
    let Ok((_, Some(text))) = file(root, false) else {
        return Vec::new();
    };
    let mut in_block = false;
    let mut in_provider = false;
    let mut ids = Vec::new();
    let target = format!("{provider}:");
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == BEGIN {
            in_block = true;
            in_provider = false;
            continue;
        }
        if trimmed == END {
            break;
        }
        if !in_block {
            continue;
        }
        if trimmed == format!("{PROVIDER}:") || trimmed == format!("{OPENAI_PROVIDER}:") {
            in_provider = trimmed == target;
            continue;
        }
        if in_provider && let Some(rest) = trimmed.strip_prefix("- id:") {
            let raw = rest.trim();
            let id = serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_owned());
            if !id.is_empty() && !ids.iter().any(|kept| kept == &id) {
                ids.push(id);
            }
        }
    }
    ids
}

fn sync_with(
    root: &Path,
    wanted: Option<(&str, Header, &[String], &[String])>,
) -> Result<(), String> {
    let block = wanted.map(|(url, header, claude, openai)| provider(url, header, claude, openai));
    let (path, text) = file(root, block.is_some())?;
    let Some(merged) = merged(text.as_deref().unwrap_or(""), block.as_deref())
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

/// The file omp reads its providers from, as omp finds it (`models.yml`, else
/// `models.yaml`), and what it holds; none where there is none. omp makes a `models.yml`
/// of a `models.json` only where it finds no `.yml`, so a new one would hide the person's
/// own models: where only `models.json` stands, it is left alone.
fn file(root: &Path, wanted: bool) -> Result<(PathBuf, Option<String>), String> {
    for name in ["models.yml", "models.yaml"] {
        let path = root.join(name);
        match std::fs::read_to_string(&path) {
            Ok(text) => return Ok((path, Some(text))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    let yml = root.join("models.yml");
    if wanted && root.join("models.json").exists() {
        return Err(format!(
            "{} holds your models and omp reads no other file then; move them to models.yml",
            root.join("models.json").display()
        ));
    }
    Ok((yml, None))
}

/// `text` in place of the file: the whole of it in one write that omp never reads half of,
/// through the file that a link names. A new file is the owner's alone, as omp makes its own.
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

/// The provider block lines, from column 0. The key is not among them: it is a command that
/// prints [`KEY`] where the variable is set, in the process that reads it.
///
/// A `bearer` key is the provider's `apiKey`, which omp sends as `Authorization: Bearer`. An
/// `x-api-key` goes in that header alone: `auth: none` keeps omp from adding the bearer
/// that it would send for an `apiKey`.
///
/// For a mixed gateway serving both Anthropic and OpenAI models (such as CLIProxyAPI with
/// `gpt-6.3-astra`), writes explicit partitioned model lists under `claude-gateway`
/// (`anthropic-messages`) and `openai-gateway` (`openai-responses`) so OpenAI models are
/// never advertised under the Anthropic protocol. For Claude-only gateways, keeps
/// `discovery: openai-models-list` on `claude-gateway`.
fn provider(
    url: &str,
    header: Header,
    claude_models: &[String],
    openai_models: &[String],
) -> String {
    let reference = format!("\"!printenv {KEY}\"");
    let key = match header {
        Header::Bearer => format!("  apiKey: {reference}\n"),
        Header::XApiKey => format!("  auth: none\n  headers:\n    X-Api-Key: {reference}\n"),
    };
    let mut out = String::new();
    if openai_models.is_empty() {
        out.push_str(&format!(
            "{PROVIDER}:\n  baseUrl: {}\n  api: anthropic-messages\n{key}  discovery:\n    type: openai-models-list\n",
            // A JSON string is a YAML double-quoted one.
            serde_json::to_string(url).unwrap_or_default(),
        ));
    } else {
        if !claude_models.is_empty() {
            out.push_str(&format!(
                "{PROVIDER}:\n  baseUrl: {}\n  api: anthropic-messages\n{key}  models:\n",
                serde_json::to_string(url).unwrap_or_default(),
            ));
            for id in claude_models {
                out.push_str(&format!(
                    "    - id: {}\n      reasoning: true\n      input: [text, image]\n      contextWindow: {CLAUDE_CONTEXT_WINDOW}\n      maxTokens: {CLAUDE_MAX_TOKENS}\n      thinking: {{ mode: anthropic-adaptive, efforts: [low, medium, high, xhigh, max], supportsDisplay: true }}\n",
                    serde_json::to_string(id).unwrap_or_default(),
                ));
            }
        }
        let openai_url = format!("{url}/v1");
        out.push_str(&format!(
            "{OPENAI_PROVIDER}:\n  baseUrl: {}\n  api: openai-responses\n{key}  models:\n",
            serde_json::to_string(&openai_url).unwrap_or_default(),
        ));
        for id in openai_models {
            out.push_str(&format!(
                "    - id: {}\n      reasoning: true\n      input: [text, image]\n      contextWindow: {OPENAI_CONTEXT_WINDOW}\n      maxTokens: {OPENAI_MAX_TOKENS}\n      thinking: {{ mode: effort, efforts: [low, medium, high, xhigh, max] }}\n",
                serde_json::to_string(id).unwrap_or_default(),
            ));
        }
    }
    out
}

/// What the file is to become.
#[derive(Debug, PartialEq, Eq)]
enum Merged {
    Write(String),
    /// The file held nothing but the block.
    Remove,
}

/// `text` with the block `provider` (none: no block), or none where it is as it should be.
/// An error says, as the end of a line, why the file cannot take the block: the person's
/// own file is then left as it is.
fn merged(text: &str, provider: Option<&str>) -> Result<Option<Merged>, String> {
    let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
    let at = |mark: &str| lines.iter().position(|line| line.trim() == mark);
    let had = match (at(BEGIN), at(END)) {
        (Some(begin), Some(end)) if begin < end => {
            lines.drain(begin..=end);
            true
        }
        (None, None) => false,
        _ => return Err("has half of Steery's gateway block; remove its comment lines".into()),
    };
    let Some(provider) = provider else {
        return Ok(match (had, lines.iter().all(|line| bare(line))) {
            (false, _) => None,
            (true, true) => Some(Merged::Remove),
            (true, false) => Some(Merged::Write(lines.concat())),
        });
    };
    // What the person's own file says, as omp reads it.
    let own = crate::harness::yaml(&lines.concat())
        .ok_or("does not parse as YAML; Steery cannot add to it")?;
    for name in [PROVIDER, OPENAI_PROVIDER] {
        if name == OPENAI_PROVIDER && !provider.contains(&format!("{OPENAI_PROVIDER}:")) {
            continue;
        }
        if own.get(name).is_some() {
            return Err(format!("has a key named {name} of its own"));
        }
        if own.pointer(&format!("/providers/{name}")).is_some() {
            return Err(format!("has a provider named {name} of its own"));
        }
    }
    // The provider's lines `indent` columns in.
    let indented = |indent: usize| -> String {
        provider
            .lines()
            .map(|line| format!("{}{line}\n", " ".repeat(indent)))
            .collect()
    };
    let mut out: Vec<String> = lines.iter().map(|line| (*line).to_owned()).collect();
    let flow = |line: &str| line.starts_with(['{', '[']);
    if lines.iter().any(|line| flow(line)) {
        return Err("is not a block of keys; Steery cannot add to it".into());
    }
    match lines.iter().position(|line| line.starts_with("providers:")) {
        Some(at) => {
            let rest = lines[at]["providers:".len()..].trim();
            if !rest.is_empty() && !rest.starts_with('#') {
                return Err("has `providers` in a form that Steery cannot add to".into());
            }
            let indent = lines[at + 1..]
                .iter()
                .take_while(|line| bare(line) || line.starts_with([' ', '\t']))
                .find(|line| !bare(line))
                .map_or(2, |line| line.len() - line.trim_start().len());
            if !out[at].ends_with('\n') {
                out[at].push('\n');
            }
            let pad = " ".repeat(indent);
            out.insert(
                at + 1,
                format!("{pad}{BEGIN}\n{}{pad}{END}\n", indented(indent)),
            );
        }
        None => {
            if let Some(last) = out.last_mut()
                && !last.ends_with('\n')
            {
                last.push('\n');
            }
            out.push(format!("{BEGIN}\nproviders:\n{}{END}\n", indented(2)));
        }
    }
    let merged = out.concat();
    // As omp reads it, the file gives the block as a provider and keeps every provider and
    // key it gave before: a key the text above missed (a quoted `"providers"`) is not given
    // twice, where the last would hide the first.
    let after = crate::harness::yaml(&merged);
    let kept = |file: &serde_json::Value| {
        let keys = |file: &serde_json::Value, at: &str| -> Vec<String> {
            file.pointer(at)
                .and_then(serde_json::Value::as_object)
                .map(|map| map.keys().cloned().collect())
                .unwrap_or_default()
        };
        let providers = keys(file, "/providers");
        let added = [PROVIDER, OPENAI_PROVIDER]
            .into_iter()
            .filter(|name| provider.contains(&format!("{name}:")))
            .all(|name| {
                file.pointer(&format!("/providers/{name}/baseUrl"))
                    .is_some()
            });
        added
            && keys(&own, "/providers")
                .iter()
                .all(|name| providers.contains(name))
            && keys(&own, "").iter().all(|key| file.get(key).is_some())
    };
    if !after.as_ref().is_some_and(kept) {
        return Err("has `providers` in a form that Steery cannot add to".into());
    }
    Ok((merged != text).then_some(Merged::Write(merged)))
}

/// Whether `line` says nothing to YAML: blank, or a comment.
fn bare(line: &str) -> bool {
    let line = line.trim();
    line.is_empty() || line.starts_with('#')
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL_GIVEN: &str = "https://gw.example.com/anthropic";

    fn merge(text: &str, header: Header) -> String {
        match merged(text, Some(&provider(URL_GIVEN, header, &[], &[]))).unwrap() {
            Some(Merged::Write(merged)) => merged,
            other => panic!("{other:?}"),
        }
    }

    /// The `done` gives omp's variables, and the provider names the key's variable: the
    /// key itself is in no line that is written.
    #[test]
    fn the_key_is_in_the_variable_and_never_in_the_file() {
        let accepted = Accepted {
            address: URL_GIVEN.into(),
            key: "gw-secret-key-0123".into(),
            header: Header::XApiKey,
            line: String::new(),
        };
        let env = env(&accepted);
        assert_eq!(env[KEY], "gw-secret-key-0123");
        assert_eq!(env[URL], URL_GIVEN);
        assert_eq!(env[HEADER], "x-api-key");
        assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
        assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
        for header in [Header::Bearer, Header::XApiKey] {
            let file = merge("", header);
            assert!(!file.contains("gw-secret"), "{file}");
            assert!(file.contains(&format!("!printenv {KEY}")), "{file}");
            assert!(
                file.contains(&format!("baseUrl: \"{URL_GIVEN}\"")),
                "{file}"
            );
        }
    }

    /// A bearer key is omp's `apiKey`; an `x-api-key` is its own header with no bearer
    /// beside it.
    #[test]
    fn the_header_of_the_key_is_the_header_omp_sends() {
        let bearer = merge("", Header::Bearer);
        assert!(bearer.contains("  apiKey:"), "{bearer}");
        assert!(!bearer.contains("X-Api-Key"), "{bearer}");
        let x = merge("", Header::XApiKey);
        assert!(x.contains("auth: none"), "{x}");
        assert!(x.contains("X-Api-Key:"), "{x}");
        assert!(!x.contains("apiKey"), "{x}");
    }

    /// The person's own file keeps every byte, under the indent it uses, and is as it was
    /// once the block goes.
    #[test]
    fn a_models_yml_of_the_person_is_kept_byte_for_byte() {
        let own = "# my models\nproviders:\n    local:\n        baseUrl: http://localhost:11434\n\n# more\nother: 1\n";
        let with = merge(own, Header::Bearer);
        assert!(
            with.contains("providers:\n    "),
            "the block follows `providers:`: {with}"
        );
        assert!(
            with.contains("    claude-gateway:\n      baseUrl"),
            "{with}"
        );
        assert_eq!(
            merged(&with, Some(&provider(URL_GIVEN, Header::Bearer, &[], &[]))).unwrap(),
            None,
            "a second sync changes nothing"
        );
        assert_eq!(
            merged(&with, None).unwrap(),
            Some(Merged::Write(own.to_owned()))
        );
        // Another header takes the block's place.
        let other = merge(&with, Header::XApiKey);
        assert_eq!(other.matches("claude-gateway:").count(), 1, "{other}");
        assert!(other.contains("X-Api-Key"), "{other}");
    }

    /// A file that has no `providers` gets them at its end; one that held only the block is
    /// removed with it. A key given twice and a key that is a number, which omp reads, take
    /// the block too.
    #[test]
    fn a_file_made_for_the_block_goes_with_it() {
        let with = merge("other: 1", Header::Bearer);
        assert!(with.starts_with("other: 1\n# Steery"), "{with}");
        assert!(with.contains("\nproviders:\n  claude-gateway:\n"), "{with}");
        let without = merged(&with, None).unwrap();
        assert_eq!(without, Some(Merged::Write("other: 1\n".to_owned())));
        let alone = merge("", Header::Bearer);
        assert_eq!(merged(&alone, None).unwrap(), Some(Merged::Remove));
        assert_eq!(merged("other: 1\n", None).unwrap(), None);
        let loose = merge("8080: port\nother: 1\nother: 2\n", Header::Bearer);
        assert!(
            loose.contains("\nproviders:\n  claude-gateway:\n"),
            "{loose}"
        );
    }

    /// A file that Steery cannot add to is refused in one line, and not changed: a provider
    /// of that name also as a quoted key in a flow map, a quoted `providers` key a second
    /// block would repeat, a file that does not parse.
    #[test]
    fn a_file_that_cannot_take_the_block_is_refused() {
        let own = format!("providers:\n  {PROVIDER}:\n    baseUrl: http://x\n");
        let flow = format!(
            "providers:\n  local: {{baseUrl: http://y}}\n  \"{PROVIDER}\": {{baseUrl: http://x}}\n"
        );
        for text in [
            "providers: {}\n",
            "{\"providers\": {}}",
            own.as_str(),
            flow.as_str(),
            "\"providers\":\n  local:\n    baseUrl: http://y\n",
            "providers:\n  local: [unclosed\n",
            format!("{BEGIN}\nproviders:\n").as_str(),
        ] {
            assert!(
                merged(text, Some(&provider(URL_GIVEN, Header::Bearer, &[], &[]))).is_err(),
                "{text}"
            );
        }
    }

    /// On disk: a new file is the owner's alone, and what a link names is written through.
    #[test]
    fn the_file_is_written_whole_and_removed_with_the_variables() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("omp-gateway-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        sync_with(&root, Some((URL_GIVEN, Header::Bearer, &[], &[]))).unwrap();
        let path = root.join("models.yml");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("openai-models-list")
        );
        sync_with(&root, None).unwrap();
        assert!(!path.exists());
        // Only `models.json` stands: omp would not read the file that a sync made.
        std::fs::write(root.join("models.json"), "{}").unwrap();
        assert!(sync_with(&root, Some((URL_GIVEN, Header::Bearer, &[], &[]))).is_err());
        assert!(!path.exists());
        assert!(sync_with(&root, None).is_ok());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Mixed Claude + OpenAI gateways (such as CLIProxyAPI serving `gpt-6.3-astra`) write
    /// explicit partitioned lists under `claude-gateway` and `openai-gateway` inside Steery's
    /// managed block so OpenAI models never leak onto `anthropic-messages`, and remove both
    /// cleanly when the variables are unset.
    #[test]
    fn mixed_gateway_writes_and_removes_openai_responses_provider() {
        let claude = vec!["claude-opus-5-5".to_owned()];
        let openai = vec!["gpt-6.3-astra".to_owned(), "gpt-6.2-sol".to_owned()];
        let Merged::Write(with) = merged(
            "",
            Some(&provider(URL_GIVEN, Header::Bearer, &claude, &openai)),
        )
        .unwrap()
        .unwrap() else {
            panic!("expected write");
        };
        assert!(with.contains("claude-gateway:"), "{with}");
        assert!(with.contains("- id: \"claude-opus-5-5\""), "{with}");
        assert!(!with.contains("openai-models-list"), "{with}");
        assert!(with.contains("openai-gateway:"), "{with}");
        assert!(with.contains("api: openai-responses"), "{with}");
        assert!(
            with.contains(&format!("baseUrl: \"{URL_GIVEN}/v1\"")),
            "{with}"
        );
        assert!(with.contains("- id: \"gpt-6.3-astra\""), "{with}");
        assert!(
            with.contains("efforts: [low, medium, high, xhigh, max]"),
            "{with}"
        );
        assert_eq!(merged(&with, None).unwrap(), Some(Merged::Remove));
    }

    /// Mixed gateways (such as CLIProxyAPI) return cloaked reversed OpenAI ids when
    /// `anthropic-version` is sent on `GET /v1/models`; `sync_named` omits that header
    /// so `openai-gateway` gets clean model ids and excludes non-chat image endpoints.
    #[tokio::test]
    async fn sync_fetches_uncloaked_mixed_models_without_anthropic_version() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let read = stream.read(&mut buf).unwrap_or(0);
            let _ = tx.send(String::from_utf8_lossy(&buf[..read]).into_owned());
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n\
                      {\"data\":[{\"id\":\"claude-opus-5-5\",\"owned_by\":\"anthropic\"},{\"id\":\"gpt-6.3-astra\",\"owned_by\":\"openai\"},{\"id\":\"gpt-image-2.6\",\"owned_by\":\"openai\"}]}",
                )
                .unwrap();
        });
        let root = std::env::temp_dir().join(format!("omp-gateway-mixed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        sync_named(
            &root,
            Some((address.clone(), "secret-key".into(), Header::Bearer)),
        )
        .await
        .unwrap();
        let head = rx.recv().unwrap().to_ascii_lowercase();
        assert!(!head.contains("anthropic-version:"), "{head}");
        let text = std::fs::read_to_string(root.join("models.yml")).unwrap();
        assert!(text.contains("- id: \"claude-opus-5-5\""), "{text}");
        assert!(text.contains("- id: \"gpt-6.3-astra\""), "{text}");
        assert!(!text.contains("gpt-image-2.6"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
