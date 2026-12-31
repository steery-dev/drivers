//! The MCP servers a harness loads, read from the JSON shape omp, pi and Claude Code share:
//! `{"mcpServers": {"<name>": entry}}`, an entry being a URL server (`url`) or one run over
//! standard input and output (`command`). Only a server's name and its URL leave an entry,
//! bare ([`McpServer::new`]): never its command, arguments, environment or headers.
//!
//! Also owns the single fail-closed parser for the runtime's per-turn
//! [`ISOLATED_MCP_CONFIG_ENV`] file (`{"mcpServers": {"steery": {"url": ..., "headers": ...,
//! "timeout": ...}}}`) shared by every harness driver.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use steery_sdk::wire::harness::{McpServer, McpServers};

/// Atomically write sensitive per-turn MCP configuration bytes to `path` with owner-only `0600`
/// permissions (and `0700` parent directories on Unix), tightening any pre-existing looser mode.
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        #[cfg(unix)]
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("mcp");
    let tmp_name = format!(".{file_name}.tmp-{}-{seq}", std::process::id());
    let tmp = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let write_res: std::io::Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {err}", path.display()));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {err}", path.display()));
    }
    Ok(())
}

/// Environment variable set by the Steery runtime pointing at a turn-scoped JSON file
/// declaring only the Steery gateway MCP server (`mcpServers.steery`).
pub const ISOLATED_MCP_CONFIG_ENV: &str = "STEERY_ISOLATED_MCP_CONFIG";

/// HTTP header naming the harness on Steery MCP requests (`tools/list` and `tools/call`).
pub const HARNESS_HEADER: &str = "Steery-Harness";

/// HTTP header naming the conversation on Steery MCP requests so `tools/list` refreshes
/// attribute to the session on both local and remote hosts.
pub const EXTERNAL_ID_HEADER: &str = "Steery-External-Id";

fn clean_header_value(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && !trimmed.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0))
        .then_some(trimmed)
}

/// Ensure `headers` carries [`HARNESS_HEADER`] (preserving an existing non-empty value) and,
/// when `session_id` is provided, [`EXTERNAL_ID_HEADER`].
pub fn merge_session_headers(
    headers: &mut BTreeMap<String, String>,
    harness: &str,
    session_id: Option<&str>,
) {
    if headers
        .get(HARNESS_HEADER)
        .and_then(|v| clean_header_value(v))
        .is_none()
        && let Some(harness) = clean_header_value(harness)
    {
        headers.insert(HARNESS_HEADER.to_owned(), harness.to_owned());
    }
    if let Some(id) = session_id.and_then(clean_header_value) {
        headers.insert(EXTERNAL_ID_HEADER.to_owned(), id.to_owned());
    }
}

/// Merge [`HARNESS_HEADER`] and optional [`EXTERNAL_ID_HEADER`] into a JSON header-map field
/// (for example `"headers"` or `"http_headers"`) on an MCP server entry object.
pub fn apply_session_headers_object(
    entry: &mut serde_json::Map<String, Value>,
    field: &str,
    harness: &str,
    session_id: Option<&str>,
) {
    let mut headers: BTreeMap<String, String> = entry
        .get(field)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
        .collect();
    merge_session_headers(&mut headers, harness, session_id);
    if !headers.is_empty() {
        let map: serde_json::Map<String, Value> = headers
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect();
        entry.insert(field.to_owned(), Value::Object(map));
    }
}

/// Merge [`HARNESS_HEADER`] and optional [`EXTERNAL_ID_HEADER`] into an ACP HTTP `mcpServers`
/// entry whose `"headers"` field is an array of `{"name": ..., "value": ...}` objects.
pub fn apply_session_headers_list(
    entry: &mut serde_json::Map<String, Value>,
    harness: &str,
    session_id: Option<&str>,
) {
    let mut headers: BTreeMap<String, String> = entry
        .get("headers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?;
            let value = item.get("value")?.as_str()?;
            Some((name.to_owned(), value.to_owned()))
        })
        .collect();
    merge_session_headers(&mut headers, harness, session_id);
    if !headers.is_empty() {
        let list: Vec<Value> = headers
            .into_iter()
            .map(|(name, value)| serde_json::json!({ "name": name, "value": value }))
            .collect();
        entry.insert("headers".to_owned(), Value::Array(list));
    }
}

/// Validated Steery gateway MCP server descriptor parsed from [`ISOLATED_MCP_CONFIG_ENV`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsolatedSteeryMcp {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub timeout: Option<u64>,
}

/// Read and validate [`ISOLATED_MCP_CONFIG_ENV`] from the current process environment.
///
/// Fails closed whenever the variable is set: an empty value, unreadable file, invalid JSON,
/// missing `mcpServers.steery`, invalid URL, invalid headers, or invalid timeout returns `Err`
/// rather than falling back to global or staged MCP configuration. Returns `Ok(None)` only
/// when the environment variable is unset.
pub fn isolated_steery_mcp() -> Result<Option<IsolatedSteeryMcp>, String> {
    let Some(raw) = std::env::var_os(ISOLATED_MCP_CONFIG_ENV) else {
        return Ok(None);
    };
    isolated_steery_mcp_from(Some(Path::new(&raw)))
}

/// Fail-closed variant of [`isolated_steery_mcp`] accepting an explicit optional path.
/// Returns `Ok(None)` only when `path` is `None`.
pub fn isolated_steery_mcp_from(path: Option<&Path>) -> Result<Option<IsolatedSteeryMcp>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    if path.as_os_str().is_empty()
        || path
            .to_str()
            .is_some_and(|text| text.trim().is_empty())
    {
        return Err(format!("{ISOLATED_MCP_CONFIG_ENV} is set but empty"));
    }
    parse_isolated_steery_mcp(path).map(Some)
}

/// Parse and strictly validate a `STEERY_ISOLATED_MCP_CONFIG` JSON file.
pub fn parse_isolated_steery_mcp(path: &Path) -> Result<IsolatedSteeryMcp, String> {
    let bytes = std::fs::read(path).map_err(|e| {
        format!(
            "cannot read {ISOLATED_MCP_CONFIG_ENV} ({}): {e}",
            path.display()
        )
    })?;
    let trimmed = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
    let doc: Value = serde_json::from_slice(trimmed).map_err(|e| {
        format!(
            "invalid JSON in {ISOLATED_MCP_CONFIG_ENV} ({}): {e}",
            path.display()
        )
    })?;
    let server = doc
        .pointer("/mcpServers/steery")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            format!(
                "{ISOLATED_MCP_CONFIG_ENV} ({}) is missing object `mcpServers.steery`",
                path.display()
            )
        })?;
    let url = server
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            format!(
                "{ISOLATED_MCP_CONFIG_ENV} ({}) is missing `mcpServers.steery.url`",
                path.display()
            )
        })?;
    validate_mcp_url(url)?;
    let mut headers = BTreeMap::new();
    if let Some(raw_headers) = server.get("headers") {
        let map = raw_headers.as_object().ok_or_else(|| {
            format!(
                "{ISOLATED_MCP_CONFIG_ENV} ({}): `mcpServers.steery.headers` must be an object",
                path.display()
            )
        })?;
        for (key, value) in map {
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            {
                return Err(format!(
                    "{ISOLATED_MCP_CONFIG_ENV} ({}): invalid header name `{key}`",
                    path.display()
                ));
            }
            let text = value.as_str().ok_or_else(|| {
                format!(
                    "{ISOLATED_MCP_CONFIG_ENV} ({}): header `{key}` must be a string",
                    path.display()
                )
            })?;
            if text.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
                return Err(format!(
                    "{ISOLATED_MCP_CONFIG_ENV} ({}): header `{key}` contains control characters",
                    path.display()
                ));
            }
            headers.insert(key.clone(), text.to_owned());
        }
    }
    let timeout = match server.get("timeout") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let secs = value.as_u64().ok_or_else(|| {
                format!(
                    "{ISOLATED_MCP_CONFIG_ENV} ({}): `mcpServers.steery.timeout` must be a non-negative integer",
                    path.display()
                )
            })?;
            Some(secs)
        }
    };
    Ok(IsolatedSteeryMcp {
        url: url.to_owned(),
        headers,
        timeout,
    })
}

fn validate_mcp_url(url: &str) -> Result<(), String> {
    if url
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(format!(
            "{ISOLATED_MCP_CONFIG_ENV}: invalid Steery MCP url `{url}`"
        ));
    }
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| {
            format!("{ISOLATED_MCP_CONFIG_ENV}: Steery MCP url must be http:// or https://")
        })?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(format!(
            "{ISOLATED_MCP_CONFIG_ENV}: Steery MCP url is missing host"
        ));
    }
    if let Some(port_text) = authority
        .strip_prefix("127.0.0.1:")
        .or_else(|| authority.strip_prefix("localhost:"))
    {
        match port_text.parse::<u16>() {
            Ok(port) if port > 0 => {}
            _ => {
                return Err(format!(
                    "{ISOLATED_MCP_CONFIG_ENV}: Steery MCP url has invalid port `{port_text}`"
                ));
            }
        }
    }
    Ok(())
}

/// A JSON file, a leading byte-order mark allowed; none where it is missing or no JSON.
pub fn json(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes)).ok()
}

/// Each server `config` names under `mcpServers`, with its entry.
pub fn entries(config: &Value) -> impl Iterator<Item = (&str, &Value)> {
    config
        .get("mcpServers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, entry)| (name.as_str(), entry))
}

/// The strings of the array at `key` in `config`: a list of server names.
pub fn names<'a>(config: &'a Value, key: &str) -> impl Iterator<Item = &'a str> {
    config
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

/// Servers by name, the first entry of a name deciding it, whether it is on or off: a
/// harness's sources are added from the one it ranks highest.
#[derive(Debug, Default)]
pub struct Servers(Vec<(McpServer, bool)>);

impl Servers {
    /// `name`, as `entry` says it, on or off, unless an entry of that name came first. Its
    /// URL is its entry's `url`, where it runs no `command`.
    pub fn add(&mut self, name: &str, entry: &Value, on: bool) {
        if self.0.iter().any(|(server, _)| server.server == name) {
            return;
        }
        let url = entry
            .get("url")
            .and_then(Value::as_str)
            .filter(|_| entry.get("command").is_none());
        self.0.push((McpServer::new(name, url), on));
    }

    /// Turn the server named `name` off, wherever it came from.
    pub fn off(&mut self, name: &str) {
        for (server, on) in &mut self.0 {
            if server.server == name {
                *on = false;
            }
        }
    }

    /// The servers that are on.
    pub fn on(self) -> Vec<McpServer> {
        self.0
            .into_iter()
            .filter_map(|(server, on)| on.then_some(server))
            .collect()
    }
}

/// Read Steery's staged `<config>` MCP server descriptor from a JSON file, handling both
/// `{"mcpServers": {"steery": {"url" | "httpUrl": "..."}}}` (omp, Claude Code, Gemini, pi) and
/// top-level `{"url" | "httpUrl": "..."}` (Codex, Antigravity) shapes.
///
/// Opens the descriptor without following symlinks and enforces a size bound so a tampered
/// symlink under `<config>` cannot expose arbitrary host files.
pub fn staged_steery(path: &Path) -> Option<McpServer> {
    const MAX_STAGED_BYTES: u64 = 1 << 20;
    let bytes = crate::confine::read_regular_bytes(path, Some(MAX_STAGED_BYTES)).ok()?;
    let trimmed = bytes.strip_prefix("\u{feff}".as_bytes()).unwrap_or(&bytes);
    let value: Value = serde_json::from_slice(trimmed).ok()?;
    let entry = value
        .get("mcpServers")
        .and_then(|servers| servers.get("steery"))
        .unwrap_or(&value);
    let url = ["httpUrl", "url"]
        .iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_str))
        .filter(|url| !url.is_empty())?;
    Some(McpServer::new("steery", Some(url)))
}

/// Partition host-configured MCP servers for bare-engine drivers that isolate Steery-managed turns
/// to Steery's own gateway MCP server (`steery`).
///
/// Managed-reachable servers (`staged` Steery descriptor from `<config>`, or a host `steery`
/// entry if unstaged) stay in `servers`; all other host-local servers go into `ambient`. When
/// talking to a runtime that agreed on `mcp/list` version 1, `steery_sdk::serve` folds `ambient`
/// back into `servers` and omits `ambient`.
pub fn split_bare_engine(
    configured: Vec<McpServer>,
    staged: Option<McpServer>,
    complete: bool,
    watch: Vec<PathBuf>,
) -> McpServers {
    let mut servers = Vec::new();
    let mut ambient = Vec::new();
    if let Some(steery) = staged {
        servers.push(steery);
    }
    for server in configured {
        if server.server.trim().eq_ignore_ascii_case("steery") {
            if servers.is_empty() {
                servers.push(server);
            }
        } else {
            ambient.push(server);
        }
    }
    McpServers {
        servers,
        ambient,
        complete,
        watch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_steery_mcp_parses_valid_config_and_fails_closed_on_errors() {
        let dir = std::env::temp_dir().join(format!("steery-iso-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Unset (None) -> Ok(None).
        assert_eq!(isolated_steery_mcp_from(None).unwrap(), None);

        // Empty or whitespace path -> Err (fail closed).
        assert!(isolated_steery_mcp_from(Some(Path::new(""))).is_err());
        assert!(isolated_steery_mcp_from(Some(Path::new("   "))).is_err());

        // Missing file -> Err (fail closed).
        assert!(isolated_steery_mcp_from(Some(&dir.join("missing.json"))).is_err());

        // Valid full config preserves url, headers, and timeout.
        let valid = dir.join("valid.json");
        std::fs::write(
            &valid,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:7777/mcp?workspace=ws1","headers":{"Steery-Harness":"omp","Steery-External-Id":"ext-1"},"timeout":600}}}"#,
        )
        .unwrap();
        let parsed = isolated_steery_mcp_from(Some(&valid))
            .unwrap()
            .expect("parsed");
        assert_eq!(parsed.url, "http://127.0.0.1:7777/mcp?workspace=ws1");
        assert_eq!(parsed.timeout, Some(600));
        assert_eq!(
            parsed.headers.get("Steery-Harness").map(String::as_str),
            Some("omp")
        );
        assert_eq!(
            parsed.headers.get("Steery-External-Id").map(String::as_str),
            Some("ext-1")
        );

        // Valid minimal config (url only, headers & timeout omitted).
        let minimal = dir.join("minimal.json");
        std::fs::write(
            &minimal,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:8080/mcp"}}}"#,
        )
        .unwrap();
        let parsed = isolated_steery_mcp_from(Some(&minimal))
            .unwrap()
            .expect("minimal");
        assert_eq!(parsed.url, "http://127.0.0.1:8080/mcp");
        assert!(parsed.headers.is_empty());
        assert_eq!(parsed.timeout, None);

        // Corrupt / invalid variants must all fail closed.
        for (name, body) in [
            ("corrupt.json", "{not json"),
            ("empty-servers.json", r#"{"mcpServers":{}}"#),
            ("no-url.json", r#"{"mcpServers":{"steery":{}}}"#),
            (
                "bad-scheme.json",
                r#"{"mcpServers":{"steery":{"url":"file:///etc/passwd"}}}"#,
            ),
            (
                "port-zero.json",
                r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:0/mcp"}}}"#,
            ),
            (
                "bad-header-name.json",
                r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:7777/mcp","headers":{"Bad Header":"x"}}}}"#,
            ),
            (
                "bad-header-val.json",
                r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:7777/mcp","headers":{"X-A":"a\nb"}}}}"#,
            ),
            (
                "bad-timeout.json",
                r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:7777/mcp","timeout":"600"}}}"#,
            ),
        ] {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            assert!(
                isolated_steery_mcp_from(Some(&p)).is_err(),
                "{name} must fail closed"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn split_bare_engine_partitions_steery_from_ambient() {
        let listed = split_bare_engine(
            vec![
                McpServer::new("Steery", Some("https://steery.dev/mcp")),
                McpServer::new("github", Some("https://api.githubcopilot.com/mcp")),
                McpServer::new("files", None),
            ],
            None,
            false,
            vec![PathBuf::from("/tmp/mcp.json")],
        );
        assert_eq!(listed.servers.len(), 1);
        assert_eq!(listed.servers[0].server, "Steery");
        assert_eq!(listed.ambient.len(), 2);
        assert_eq!(listed.ambient[0].server, "github");
        assert_eq!(listed.ambient[1].server, "files");
        assert!(!listed.complete);
        assert_eq!(listed.watch, vec![PathBuf::from("/tmp/mcp.json")]);

        // Staged `<config>` steery descriptor populates `servers` even when host configs omit it,
        // and deduplicates if a host config also lists `steery`.
        let with_staged = split_bare_engine(
            vec![
                McpServer::new("steery", Some("https://old.example/mcp")),
                McpServer::new("github", Some("https://api.githubcopilot.com/mcp")),
            ],
            Some(McpServer::new("steery", Some("http://127.0.0.1:7777/mcp"))),
            false,
            vec![PathBuf::from("/tmp/staged.json")],
        );
        assert_eq!(with_staged.servers.len(), 1);
        assert_eq!(with_staged.servers[0].server, "steery");
        assert_eq!(
            with_staged.servers[0].url.as_deref(),
            Some("http://127.0.0.1:7777/mcp")
        );
        assert_eq!(with_staged.ambient.len(), 1);
        assert_eq!(with_staged.ambient[0].server, "github");
    }

    #[test]
    fn staged_steery_reads_nested_and_top_level_descriptors_and_scrubs_secrets() {
        let dir = std::env::temp_dir().join(format!("steery-staged-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let nested_url = dir.join("omp.json");
        std::fs::write(
            &nested_url,
            r#"{"mcpServers":{"steery":{"type":"http","url":"http://127.0.0.1:7777/mcp?token=SECRET"}}}"#,
        )
        .unwrap();
        let s1 = staged_steery(&nested_url).expect("nested url");
        assert_eq!(s1.server, "steery");
        assert_eq!(s1.url.as_deref(), Some("http://127.0.0.1:7777/mcp"));

        let nested_http = dir.join("gemini.json");
        std::fs::write(
            &nested_http,
            r#"{"mcpServers":{"steery":{"httpUrl":"http://127.0.0.1:8888/mcp#frag"}}}"#,
        )
        .unwrap();
        let s2 = staged_steery(&nested_http).expect("nested httpUrl");
        assert_eq!(s2.url.as_deref(), Some("http://127.0.0.1:8888/mcp"));

        let flat = dir.join("codex.json");
        std::fs::write(
            &flat,
            r#"{"type":"http","name":"steery","url":"http://127.0.0.1:9999/mcp"}"#,
        )
        .unwrap();
        let s3 = staged_steery(&flat).expect("flat url");
        assert_eq!(s3.url.as_deref(), Some("http://127.0.0.1:9999/mcp"));

        assert_eq!(staged_steery(&dir.join("missing.json")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_header_helpers_merge_harness_and_external_id_cleanly() {
        let mut map = BTreeMap::new();
        map.insert("X-Custom".to_owned(), "keep".to_owned());
        merge_session_headers(&mut map, "claude-code", Some("ses-1"));
        assert_eq!(map.get("X-Custom").map(String::as_str), Some("keep"));
        assert_eq!(
            map.get(HARNESS_HEADER).map(String::as_str),
            Some("claude-code")
        );
        assert_eq!(
            map.get(EXTERNAL_ID_HEADER).map(String::as_str),
            Some("ses-1")
        );

        // Control characters and blank session ids are ignored.
        let mut safe = BTreeMap::new();
        merge_session_headers(&mut safe, "codex", Some("bad\nid"));
        assert_eq!(safe.get(HARNESS_HEADER).map(String::as_str), Some("codex"));
        assert!(!safe.contains_key(EXTERNAL_ID_HEADER));

        // JSON header-map object helper preserves existing keys.
        let mut obj = serde_json::Map::new();
        obj.insert("http_headers".into(), serde_json::json!({"X-A": "1"}));
        apply_session_headers_object(&mut obj, "http_headers", "codex", Some("thr-9"));
        assert_eq!(obj["http_headers"]["X-A"], "1");
        assert_eq!(obj["http_headers"][HARNESS_HEADER], "codex");
        assert_eq!(obj["http_headers"][EXTERNAL_ID_HEADER], "thr-9");

        // ACP header-list helper preserves existing headers and inserts missing ones.
        let mut acp = serde_json::Map::new();
        acp.insert(
            "headers".into(),
            serde_json::json!([{"name": "Steery-Harness", "value": "antigravity"}]),
        );
        apply_session_headers_list(&mut acp, "antigravity", Some("conv-42"));
        assert_eq!(
            acp["headers"],
            serde_json::json!([
                {"name": "Steery-External-Id", "value": "conv-42"},
                {"name": "Steery-Harness", "value": "antigravity"}
            ])
        );
    }

    #[test]
    fn write_private_file_writes_0600_and_tightens_existing_file() {
        let dir = std::env::temp_dir().join(format!("steery-private-mcp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let nested = dir.join("omp-pkg").join(".mcp.json");

        write_private_file(&nested, br#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:7777/mcp"}}}"#)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&nested).unwrap(),
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:7777/mcp"}}}"#
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "private MCP file must be mode 0600");
            let dir_mode = std::fs::metadata(nested.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "created parent dir must be mode 0700");

            // Pre-existing 0644 file is atomically replaced and tightened back to 0600.
            std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o644)).unwrap();
            write_private_file(&nested, br#"{"mcpServers":{}}"#).unwrap();
            let tightened = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(tightened, 0o600, "existing looser file must tighten to 0600");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
