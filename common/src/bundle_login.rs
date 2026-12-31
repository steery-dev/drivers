//! Direct browser OAuth 2.0 PKCE login for isolated AI bundles (`<driver> bundle-login`).
//!
//! Runs a loopback HTTP callback server, prints the provider authorize URL on stdout so Steery's
//! HUD exposes a direct browser button, opens the default browser, verifies the CSRF state and
//! PKCE verifier, exchanges the authorization code for OAuth tokens via `curl`, and writes only
//! minimal `0600` credential files into the isolated bundle directory (`CODEX_HOME` or
//! `CLAUDE_CONFIG_DIR`). Never invokes third-party CLIs during login and never touches host files.

use std::ffi::OsStr;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use steery_sdk::start::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::bundle_probe::{
    CLAUDE_CLIENT_ID, CLAUDE_OAUTH_SCOPE, CLAUDE_REFRESH_URL, CODEX_CLIENT_ID, CODEX_REFRESH_URL,
    decode_jwt_payload, form_encode, https_json, https_post_status, utc,
};
use crate::fs::write_json_0600;

const CODEX_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const CODEX_CALLBACK_PORT: u16 = 1455;
const CODEX_CALLBACK_PATH: &str = "/auth/callback";
const CODEX_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";

const CLAUDE_AUTH_URL: &str = "https://claude.ai/oauth/authorize";
const CLAUDE_CALLBACK_PORT: u16 = 54545;
const CLAUDE_CALLBACK_PATH: &str = "/callback";
const CLAUDE_REDIRECT_URI: &str = "http://localhost:54545/callback";
const CLAUDE_AUTHORIZE_SCOPE: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

/// Bound on waiting for the browser OAuth redirect (under the Mac door's 590 s ceiling).
const LOGIN_TIMEOUT: Duration = Duration::from_secs(540);
/// Bound on reading one local HTTP callback request so stray connections never stall login.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HTTP_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone)]
struct Pkce {
    verifier: String,
    challenge: String,
}

impl Pkce {
    fn generate() -> Result<Self, String> {
        let mut raw = [0u8; 96];
        fill_random(&mut raw)?;
        let verifier = encode_base64url(&raw);
        let digest = Sha256::digest(verifier.as_bytes());
        let challenge = encode_base64url(&digest);
        Ok(Self {
            verifier,
            challenge,
        })
    }
}

fn generate_state() -> Result<String, String> {
    let mut raw = [0u8; 32];
    fill_random(&mut raw)?;
    Ok(encode_base64url(&raw))
}

fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|err| format!("failed to open /dev/urandom: {err}"))?;
    file.read_exact(buf)
        .map_err(|err| format!("failed to read random bytes: {err}"))
}

fn encode_base64url(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        }
    }
    out
}

fn eq_ct(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_query_params(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('=') {
            Some((k, v)) => (percent_decode(k), percent_decode(v)),
            None => (percent_decode(part), String::new()),
        })
        .collect()
}

struct CallbackServer {
    v4: TcpListener,
    v6: Option<TcpListener>,
}

struct CallbackCode {
    code: String,
    state: String,
}

impl CallbackServer {
    async fn bind(port: u16) -> Result<Self, String> {
        let v4 = TcpListener::bind(("127.0.0.1", port)).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::AddrInUse {
                format!(
                    "Local OAuth callback port {port} is already in use. Close any other sign-in window and try again."
                )
            } else {
                format!("Could not start local OAuth callback server on port {port}: {err}")
            }
        })?;
        // Best-effort IPv6 loopback listener on the exact same port so browsers resolving
        // `localhost` to `::1` also connect.
        let bound_port = v4.local_addr().map(|a| a.port()).unwrap_or(port);
        let v6 = TcpListener::bind(("::1", bound_port)).await.ok();
        Ok(Self { v4, v6 })
    }

    async fn accept_one(&self) -> std::io::Result<TcpStream> {
        match &self.v6 {
            Some(v6) => {
                tokio::select! {
                    res = self.v4.accept() => res.map(|(s, _)| s),
                    res = v6.accept() => res.map(|(s, _)| s),
                }
            }
            None => self.v4.accept().await.map(|(s, _)| s),
        }
    }

    async fn wait_for_code(
        &self,
        expected_path: &str,
        expected_state: &str,
        provider_label: &str,
        timeout: Duration,
    ) -> Result<CallbackCode, String> {
        tokio::time::timeout(timeout, async {
            loop {
                let Ok(mut stream) = self.accept_one().await else {
                    continue;
                };
                if let Some(outcome) =
                    handle_connection(&mut stream, expected_path, expected_state, provider_label)
                        .await
                {
                    return outcome;
                }
            }
        })
        .await
        .map_err(|_| {
            format!("{provider_label} sign-in timed out waiting for the browser callback.")
        })?
    }
}

async fn handle_connection(
    stream: &mut TcpStream,
    expected_path: &str,
    expected_state: &str,
    provider_label: &str,
) -> Option<Result<CallbackCode, String>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let read_ok = tokio::time::timeout(REQUEST_TIMEOUT, async {
        while buf.len() < MAX_HTTP_REQUEST_BYTES {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        Some(())
    })
    .await
    .ok()
    .flatten()
    .is_some();
    if !read_ok || buf.is_empty() {
        return None;
    }

    let request_text = String::from_utf8_lossy(&buf);
    let request_line = request_text.lines().next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method != "GET" {
        write_http(
            stream,
            "405 Method Not Allowed",
            "text/plain",
            "Method not allowed",
        )
        .await;
        return None;
    }

    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != expected_path {
        write_http(stream, "404 Not Found", "text/plain", "Not found").await;
        return None;
    }

    let params = parse_query_params(query);
    let get = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    };

    if let Some(err) = get("error").filter(|s| !s.is_empty()) {
        let desc = get("error_description").unwrap_or("").trim();
        let detail = if desc.is_empty() {
            format!("{provider_label} sign-in rejected ({err}).")
        } else {
            format!("{provider_label} sign-in rejected ({err}): {desc}")
        };
        let clipped: String = detail.chars().take(180).collect();
        write_http(
            stream,
            "400 Bad Request",
            "text/html; charset=utf-8",
            &render_html(
                "Sign-in could not finish",
                "Return to Steery Settings to see the error details. You can close this tab.",
            ),
        )
        .await;
        return Some(Err(clipped));
    }

    let Some(raw_code) = get("code").map(str::trim).filter(|s| !s.is_empty()) else {
        write_http(
            stream,
            "400 Bad Request",
            "text/html; charset=utf-8",
            &render_html(
                "Missing authorization code",
                "Return to Steery Settings and try signing in again.",
            ),
        )
        .await;
        return Some(Err(format!(
            "{provider_label} callback did not include an authorization code."
        )));
    };

    // Anthropic callbacks may append `#<state>` to `code`; preserve exact state precedence.
    let (code, code_state) = match raw_code.split_once('#') {
        Some((c, s)) if !s.is_empty() => (c.to_owned(), Some(s.to_owned())),
        Some((c, _)) => (c.to_owned(), None),
        None => (raw_code.to_owned(), None),
    };
    let query_state = get("state").map(str::trim).unwrap_or("");
    let effective_state = code_state.as_deref().unwrap_or(query_state);
    if !eq_ct(effective_state.as_bytes(), expected_state.as_bytes()) {
        write_http(
            stream,
            "400 Bad Request",
            "text/html; charset=utf-8",
            &render_html(
                "Sign-in session mismatch",
                "This callback did not match the active Steery sign-in. Return to Steery Settings and try again.",
            ),
        )
        .await;
        return Some(Err(format!(
            "{provider_label} callback state mismatch. Try signing in again."
        )));
    }

    write_http(
        stream,
        "200 OK",
        "text/html; charset=utf-8",
        &render_html(
            "Connected to Steery",
            "Return to Steery Settings. You can close this tab.",
        ),
    )
    .await;
    Some(Ok(CallbackCode {
        code,
        state: effective_state.to_owned(),
    }))
}

async fn write_http(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n\
         {body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn render_html(heading: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <title>{heading}</title>\
         <style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;\
         background:#faf9f5;color:#141413;display:grid;place-items:center;\
         min-height:100vh;margin:0;padding:24px}}\
         main{{max-width:420px;text-align:center}}\
         h1{{font-size:20px;font-weight:600;margin:0 0 8px}}\
         p{{font-size:14px;color:#5c5b57;line-height:1.5;margin:0}}</style>\
         </head><body><main><h1>{heading}</h1><p>{body}</p></main></body></html>"
    )
}

fn has_path_separator(name: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().contains(&b'/')
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().chars().any(std::path::is_separator)
    }
}

/// Resolve the browser launcher for `open_browser`:
/// - When `$BROWSER` is set: check the path directly if it contains a path separator, otherwise
///   look it up on `PATH`. An explicitly set empty or unresolvable `$BROWSER` returns `None`
///   (suppresses launching a local browser) and never falls back to `/usr/bin/open` or `xdg-open`.
/// - When `$BROWSER` is unset: fall back to `/usr/bin/open` on macOS or `xdg-open` on `PATH`.
fn resolve_browser_opener(browser: Option<&OsStr>, path: Option<&OsStr>) -> Option<PathBuf> {
    match browser {
        Some(named) => {
            if named.is_empty() {
                return None;
            }
            if has_path_separator(named) {
                crate::program::executable(PathBuf::from(named))
            } else {
                crate::program::on_path_in(named, path)
            }
        }
        None => {
            if cfg!(target_os = "macos") {
                Some(PathBuf::from("/usr/bin/open"))
            } else {
                crate::program::on_path_in(OsStr::new("xdg-open"), path)
            }
        }
    }
}

/// Open `url` with the program that `$BROWSER` names when `$BROWSER` is set (suppressing the
/// launch if `$BROWSER` is empty or unresolvable), else in this computer's own browser. Steery
/// sets `$BROWSER` to a no-op or pipe opener when the person signs in on another device.
fn open_browser(url: &str) {
    if !url.starts_with("https://") || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return;
    }
    let opener = resolve_browser_opener(
        std::env::var_os("BROWSER").as_deref(),
        std::env::var_os("PATH").as_deref(),
    );
    if let Some(opener) = opener {
        // The launcher must outlive the handle we drop while we wait for the callback.
        let _ = crate::program::helper(&opener)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(false)
            .spawn_async();
    }
}

fn emit_authorize_url(url: &str) {
    println!("{url}");
    let _ = std::io::stdout().flush();
    open_browser(url);
}

fn format_oauth_error(provider: &str, status: u16, raw: &[u8], secrets: &[&str]) -> String {
    let parsed = serde_json::from_slice::<Value>(raw).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| {
            v["error"]
                .as_str()
                .or_else(|| v["error"]["code"].as_str())
                .or_else(|| v["code"].as_str())
        })
        .unwrap_or("");
    let desc = parsed
        .as_ref()
        .and_then(|v| {
            v["error_description"]
                .as_str()
                .or_else(|| v["error"]["message"].as_str())
                .or_else(|| v["message"].as_str())
        })
        .unwrap_or("");
    let mut detail = if !code.is_empty() && !desc.is_empty() {
        format!("{provider} token exchange failed ({code}): {desc}")
    } else if !code.is_empty() {
        format!("{provider} token exchange failed ({code}, HTTP {status}).")
    } else {
        format!("{provider} token exchange failed (HTTP {status}).")
    };
    for secret in secrets {
        if !secret.is_empty() {
            detail = detail.replace(secret, "[REDACTED]");
        }
    }
    detail.chars().take(180).collect()
}

/// Interactive browser OAuth 2.0 PKCE login for Codex writing only `$CODEX_HOME/auth.json` (`0600`).
pub async fn login_codex(codex_home: &Path) -> Result<(), String> {
    let server = CallbackServer::bind(CODEX_CALLBACK_PORT).await?;
    login_codex_with(
        codex_home,
        &server,
        CODEX_REDIRECT_URI,
        CODEX_REFRESH_URL,
        LOGIN_TIMEOUT,
        emit_authorize_url,
    )
    .await
}

async fn login_codex_with(
    codex_home: &Path,
    server: &CallbackServer,
    redirect_uri: &str,
    token_url: &str,
    timeout: Duration,
    present_url: impl FnOnce(&str),
) -> Result<(), String> {
    let pkce = Pkce::generate()?;
    let state = generate_state()?;
    let auth_url = format!(
        "{CODEX_AUTH_URL}?client_id={}&response_type=code&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256&prompt=login&id_token_add_organizations=true&codex_cli_simplified_flow=true",
        form_encode(CODEX_CLIENT_ID),
        form_encode(redirect_uri),
        form_encode("openid email profile offline_access"),
        form_encode(&state),
        form_encode(&pkce.challenge),
    );
    present_url(&auth_url);

    let cb = server
        .wait_for_code(CODEX_CALLBACK_PATH, &state, "Codex", timeout)
        .await?;

    let body = format!(
        "grant_type=authorization_code&client_id={}&code={}&redirect_uri={}&code_verifier={}",
        form_encode(CODEX_CLIENT_ID),
        form_encode(&cb.code),
        form_encode(redirect_uri),
        form_encode(&pkce.verifier),
    );
    let headers = [
        ("Content-Type", "application/x-www-form-urlencoded"),
        ("Accept", "application/json"),
    ];
    let (status, raw) = https_post_status(token_url, &headers, &body, &[&cb.code, &pkce.verifier])
        .await
        .map_err(|why| format!("Codex OAuth token exchange failed: {why}"))?;
    if status != 200 {
        return Err(format_oauth_error(
            "Codex",
            status,
            &raw,
            &[&cb.code, &pkce.verifier],
        ));
    }

    let resp: Value = serde_json::from_slice(&raw)
        .map_err(|_| "Codex OAuth token response was not valid JSON.".to_owned())?;
    let access_token = resp["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Codex OAuth token response omitted access_token.".to_owned())?;
    let refresh_token = resp["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let id_token = resp["id_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let expires_in = resp["expires_in"]
        .as_i64()
        .map(|secs| secs.clamp(60, 365 * 24 * 60 * 60))
        .unwrap_or(60 * 60);
    let now = DateTime::<Utc>::from(std::time::SystemTime::now());
    let expires_at = utc(now + chrono::Duration::seconds(expires_in));

    let account_id = decode_jwt_payload(id_token).and_then(|claims| {
        claims["https://api.openai.com/auth"]["chatgpt_account_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    });

    let mut tokens = Map::new();
    if !id_token.is_empty() {
        tokens.insert("id_token".into(), Value::String(id_token.to_owned()));
    }
    tokens.insert(
        "access_token".into(),
        Value::String(access_token.to_owned()),
    );
    if !refresh_token.is_empty() {
        tokens.insert(
            "refresh_token".into(),
            Value::String(refresh_token.to_owned()),
        );
    }
    if let Some(acct) = account_id {
        tokens.insert("account_id".into(), Value::String(acct));
    }
    tokens.insert("expires_at".into(), Value::String(expires_at));
    tokens.insert(
        "oauth_provenance".into(),
        json!({
            "issuer": "https://auth.openai.com",
            "client_id": CODEX_CLIENT_ID,
        }),
    );

    let auth_doc = json!({
        "auth_mode": "chatgpt",
        "OPENAI_API_KEY": Value::Null,
        "tokens": Value::Object(tokens),
        "last_refresh": utc(now),
    });
    write_json_0600(&codex_home.join("auth.json"), &auth_doc)
        .map_err(|err| format!("writing Codex credentials: {err}"))?;
    Ok(())
}

/// Interactive browser OAuth 2.0 PKCE login for Claude Code writing minimal `.credentials.json`
/// and `.claude.json` (`0600`) inside `claude_config_dir`.
pub async fn login_claude(claude_config_dir: &Path) -> Result<(), String> {
    let server = CallbackServer::bind(CLAUDE_CALLBACK_PORT).await?;
    login_claude_with(
        claude_config_dir,
        &server,
        CLAUDE_REDIRECT_URI,
        CLAUDE_REFRESH_URL,
        Some(CLAUDE_PROFILE_URL),
        LOGIN_TIMEOUT,
        emit_authorize_url,
    )
    .await
}

fn claude_exchange_body(
    code: &str,
    redirect_uri: &str,
    client_id: &str,
    code_verifier: &str,
    state: &str,
) -> Result<String, String> {
    // Preserve native Claude Code key order on the wire (grant_type, code, redirect_uri,
    // client_id, code_verifier, state).
    let q = |s: &str| serde_json::to_string(s).map_err(|err| err.to_string());
    Ok(format!(
        "{{\"grant_type\":\"authorization_code\",\"code\":{},\"redirect_uri\":{},\"client_id\":{},\"code_verifier\":{},\"state\":{}}}",
        q(code)?,
        q(redirect_uri)?,
        q(client_id)?,
        q(code_verifier)?,
        q(state)?,
    ))
}

fn subscription_type_from_org(
    org_type: &str,
    has_max: bool,
    has_pro: bool,
) -> Option<&'static str> {
    match org_type.trim().to_ascii_lowercase().as_str() {
        "claude_max" | "max" => Some("max"),
        "claude_pro" | "pro" => Some("pro"),
        "claude_team" | "team" => Some("team"),
        "claude_enterprise" | "enterprise" => Some("enterprise"),
        _ if has_max => Some("max"),
        _ if has_pro => Some("pro"),
        _ => None,
    }
}

async fn login_claude_with(
    claude_config_dir: &Path,
    server: &CallbackServer,
    redirect_uri: &str,
    token_url: &str,
    profile_url: Option<&'static str>,
    timeout: Duration,
    present_url: impl FnOnce(&str),
) -> Result<(), String> {
    let pkce = Pkce::generate()?;
    let state = generate_state()?;
    let auth_url = format!(
        "{CLAUDE_AUTH_URL}?code=true&client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}",
        form_encode(CLAUDE_CLIENT_ID),
        form_encode(redirect_uri),
        form_encode(CLAUDE_AUTHORIZE_SCOPE),
        form_encode(&pkce.challenge),
        form_encode(&state),
    );
    present_url(&auth_url);

    let cb = server
        .wait_for_code(CLAUDE_CALLBACK_PATH, &state, "Claude Code", timeout)
        .await?;

    let body = claude_exchange_body(
        &cb.code,
        redirect_uri,
        CLAUDE_CLIENT_ID,
        &pkce.verifier,
        &cb.state,
    )?;
    let headers = [
        ("Accept", "application/json, text/plain, */*"),
        ("Content-Type", "application/json"),
        ("User-Agent", "axios/1.15.2"),
    ];
    let (status, raw) = https_post_status(token_url, &headers, &body, &[&cb.code, &pkce.verifier])
        .await
        .map_err(|why| format!("Claude Code OAuth token exchange failed: {why}"))?;
    if status != 200 {
        return Err(format_oauth_error(
            "Claude Code",
            status,
            &raw,
            &[&cb.code, &pkce.verifier],
        ));
    }

    let resp: Value = serde_json::from_slice(&raw)
        .map_err(|_| "Claude Code OAuth token response was not valid JSON.".to_owned())?;
    let access_token = resp["access_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Claude Code OAuth token response omitted access_token.".to_owned())?;
    let refresh_token = resp["refresh_token"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    let expires_in = resp["expires_in"]
        .as_i64()
        .map(|secs| secs.clamp(60, 365 * 24 * 60 * 60))
        .unwrap_or(8 * 60 * 60);
    let now = DateTime::<Utc>::from(std::time::SystemTime::now());
    let expires_at_ms = now.timestamp_millis().saturating_add(expires_in * 1000);

    let mut email = resp["account"]["email_address"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut account_uuid = resp["account"]["uuid"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut org_uuid = resp["organization"]["uuid"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut org_name = resp["organization"]["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut org_type = resp["organization"]["organization_type"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut rate_limit_tier = resp["organization"]["rate_limit_tier"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut has_max = false;
    let mut has_pro = false;

    // Advisory profile lookup matching native Claude Code login so subscription tier and account
    // identity populate immediately without blocking login on transient profile errors.
    if let Some(url) = profile_url {
        let bearer = format!("Bearer {access_token}");
        let profile_headers = [
            ("Authorization", bearer.as_str()),
            ("anthropic-beta", "oauth-2025-04-20"),
            ("Accept", "application/json"),
            ("User-Agent", "axios/1.15.2"),
            ("Cache-Control", "no-cache"),
        ];
        if let Some(profile) = https_json(url, &profile_headers).await {
            if let Some(v) = profile["account"]["email"]
                .as_str()
                .or_else(|| profile["email"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                email = Some(v.to_owned());
            }
            if let Some(v) = profile["account"]["uuid"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                account_uuid = Some(v.to_owned());
            }
            if let Some(v) = profile["organization"]["uuid"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                org_uuid = Some(v.to_owned());
            }
            if let Some(v) = profile["organization"]["name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                org_name = Some(v.to_owned());
            }
            if let Some(v) = profile["organization"]["organization_type"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                org_type = Some(v.to_owned());
            }
            if let Some(v) = profile["organization"]["rate_limit_tier"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                rate_limit_tier = Some(v.to_owned());
            }
            has_max = profile["account"]["has_claude_max"].as_bool() == Some(true);
            has_pro = profile["account"]["has_claude_pro"].as_bool() == Some(true);
        }
    }

    let scopes: Vec<Value> = resp["scope"]
        .as_str()
        .unwrap_or(CLAUDE_OAUTH_SCOPE)
        .split_whitespace()
        .map(|s| Value::String(s.to_owned()))
        .collect();
    let sub_type = subscription_type_from_org(org_type.as_deref().unwrap_or(""), has_max, has_pro);

    let mut oauth = Map::new();
    oauth.insert("accessToken".into(), Value::String(access_token.to_owned()));
    if !refresh_token.is_empty() {
        oauth.insert(
            "refreshToken".into(),
            Value::String(refresh_token.to_owned()),
        );
    }
    oauth.insert("expiresAt".into(), json!(expires_at_ms));
    oauth.insert("scopes".into(), Value::Array(scopes));
    if let Some(sub) = sub_type {
        oauth.insert("subscriptionType".into(), Value::String(sub.to_owned()));
    }
    if let Some(tier) = &rate_limit_tier {
        oauth.insert("rateLimitTier".into(), Value::String(tier.clone()));
    }
    if let Some(uid) = &account_uuid {
        oauth.insert("accountUuid".into(), Value::String(uid.clone()));
    }
    if let Some(oid) = &org_uuid {
        oauth.insert("organizationUuid".into(), Value::String(oid.clone()));
    }

    let creds = json!({
        "claudeAiOauth": Value::Object(oauth),
    });
    write_json_0600(&claude_config_dir.join(".credentials.json"), &creds)
        .map_err(|err| format!("writing Claude Code credentials: {err}"))?;

    // Write a compact `.claude.json` so `claude auth status` and headless turns see account
    // metadata without first-run onboarding prompts or multi-hundred-KiB cache bloat.
    let mut cfg = Map::new();
    cfg.insert("hasCompletedOnboarding".into(), Value::Bool(true));
    if email.is_some() || account_uuid.is_some() || org_uuid.is_some() {
        let mut acct = Map::new();
        if let Some(uid) = account_uuid {
            acct.insert("accountUuid".into(), Value::String(uid));
        }
        if let Some(addr) = email {
            acct.insert("emailAddress".into(), Value::String(addr));
        }
        if let Some(oid) = org_uuid {
            acct.insert("organizationUuid".into(), Value::String(oid));
        }
        if let Some(name) = org_name {
            acct.insert("organizationName".into(), Value::String(name));
        }
        if let Some(ot) = org_type {
            acct.insert("organizationType".into(), Value::String(ot));
        }
        if let Some(tier) = rate_limit_tier {
            acct.insert("organizationRateLimitTier".into(), Value::String(tier));
        }
        cfg.insert("oauthAccount".into(), Value::Object(acct));
    }
    write_json_0600(&claude_config_dir.join(".claude.json"), &Value::Object(cfg))
        .map_err(|err| format!("writing Claude Code account config: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    async fn mock_token_server(
        status: &str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        (format!("http://{addr}/oauth/token"), handle)
    }

    async fn send_get(port: u16, path_and_query: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let req = format!(
            "GET {path_and_query} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        out
    }

    fn query_value(url: &str, key: &str) -> Option<String> {
        let (_, q) = url.split_once('?')?;
        parse_query_params(q)
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    #[tokio::test]
    async fn codex_pkce_login_end_to_end_writes_minimal_auth_json() {
        let server = CallbackServer::bind(0).await.unwrap();
        let port = server.v4.local_addr().unwrap().port();
        let redirect_uri = format!("http://localhost:{port}{CODEX_CALLBACK_PATH}");

        let jwt_payload = encode_base64url(
            br#"{"email":"alex@steery.dev","https://api.openai.com/auth":{"chatgpt_account_id":"acct-codex-1","chatgpt_plan_type":"pro"}}"#,
        );
        let id_token = format!("eyJhbGciOiJub25lIn0.{jwt_payload}.sig");
        let token_body = json!({
            "access_token": "codex-at",
            "refresh_token": "codex-rt",
            "id_token": id_token,
            "expires_in": 3600
        })
        .to_string();
        let (token_url, token_req_task) = mock_token_server("200 OK", &token_body).await;

        let dir =
            std::env::temp_dir().join(format!("steery-codex-login-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let captured_url = Arc::new(Mutex::new(String::new()));
        let captured_clone = captured_url.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let tx = Mutex::new(Some(tx));

        let login_task = tokio::spawn({
            let dir = dir.clone();
            let token_url = token_url.clone();
            async move {
                login_codex_with(
                    &dir,
                    &server,
                    &redirect_uri,
                    &token_url,
                    Duration::from_secs(10),
                    move |u| {
                        *captured_clone.lock().unwrap() = u.to_owned();
                        if let Some(sender) = tx.lock().unwrap().take() {
                            let _ = sender.send(u.to_owned());
                        }
                    },
                )
                .await
            }
        });

        let auth_url = rx.await.unwrap();
        assert!(auth_url.starts_with(CODEX_AUTH_URL), "{auth_url}");
        let state = query_value(&auth_url, "state").unwrap();
        let challenge = query_value(&auth_url, "code_challenge").unwrap();
        assert_eq!(
            query_value(&auth_url, "code_challenge_method").as_deref(),
            Some("S256")
        );

        // Stray request to another path is ignored without aborting login.
        let favicon = send_get(port, "/favicon.ico").await;
        assert!(favicon.starts_with("HTTP/1.1 404"), "{favicon}");

        let cb_resp = send_get(
            port,
            &format!(
                "{CODEX_CALLBACK_PATH}?code=codex-auth-code&state={}",
                form_encode(&state)
            ),
        )
        .await;
        assert!(cb_resp.starts_with("HTTP/1.1 200 OK"), "{cb_resp}");
        assert!(cb_resp.contains("Connected to Steery"), "{cb_resp}");

        login_task.await.unwrap().unwrap();
        let token_req = token_req_task.await.unwrap();
        assert!(token_req.contains("code=codex-auth-code"), "{token_req}");
        let verifier = token_req
            .split("code_verifier=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .trim();
        let recomputed = encode_base64url(&Sha256::digest(verifier.as_bytes()));
        assert_eq!(recomputed, challenge);

        let auth: Value =
            serde_json::from_slice(&std::fs::read(dir.join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["auth_mode"], "chatgpt");
        assert_eq!(auth["tokens"]["access_token"], "codex-at");
        assert_eq!(auth["tokens"]["refresh_token"], "codex-rt");
        assert_eq!(auth["tokens"]["account_id"], "acct-codex-1");
        assert_eq!(
            auth["tokens"]["oauth_provenance"]["client_id"],
            CODEX_CLIENT_ID
        );
        assert!(auth["tokens"]["expires_at"].as_str().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn claude_pkce_login_end_to_end_and_state_mismatch_rejection() {
        let server = CallbackServer::bind(0).await.unwrap();
        let port = server.v4.local_addr().unwrap().port();
        let redirect_uri = format!("http://localhost:{port}{CLAUDE_CALLBACK_PATH}");

        let token_body = json!({
            "access_token": "claude-at",
            "refresh_token": "claude-rt",
            "expires_in": 28800,
            "account": {"uuid": "acct-uuid-1", "email_address": "alex@steery.dev"},
            "organization": {
                "uuid": "org-uuid-1",
                "name": "Steery",
                "organization_type": "claude_max",
                "rate_limit_tier": "default_claude_max_20x"
            }
        })
        .to_string();
        let (token_url, token_req_task) = mock_token_server("200 OK", &token_body).await;

        let dir =
            std::env::temp_dir().join(format!("steery-claude-login-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        let tx = Mutex::new(Some(tx));

        let login_task = tokio::spawn({
            let dir = dir.clone();
            let token_url = token_url.clone();
            async move {
                login_claude_with(
                    &dir,
                    &server,
                    &redirect_uri,
                    &token_url,
                    None,
                    Duration::from_secs(10),
                    move |u| {
                        if let Some(sender) = tx.lock().unwrap().take() {
                            let _ = sender.send(u.to_owned());
                        }
                    },
                )
                .await
            }
        });

        let auth_url = rx.await.unwrap();
        assert!(auth_url.starts_with(CLAUDE_AUTH_URL), "{auth_url}");
        let state = query_value(&auth_url, "state").unwrap();
        let challenge = query_value(&auth_url, "code_challenge").unwrap();

        let cb_resp = send_get(
            port,
            &format!(
                "{CLAUDE_CALLBACK_PATH}?code=claude-auth-code&state={}",
                form_encode(&state)
            ),
        )
        .await;
        assert!(cb_resp.starts_with("HTTP/1.1 200 OK"), "{cb_resp}");

        login_task.await.unwrap().unwrap();
        let token_req = token_req_task.await.unwrap();
        assert!(
            token_req.contains("\"grant_type\":\"authorization_code\""),
            "{token_req}"
        );
        assert!(
            token_req.contains("\"code\":\"claude-auth-code\""),
            "{token_req}"
        );
        let body_json: Value =
            serde_json::from_str(token_req.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let verifier = body_json["code_verifier"].as_str().unwrap();
        assert_eq!(
            encode_base64url(&Sha256::digest(verifier.as_bytes())),
            challenge
        );

        let creds: Value =
            serde_json::from_slice(&std::fs::read(dir.join(".credentials.json")).unwrap()).unwrap();
        assert_eq!(creds["claudeAiOauth"]["accessToken"], "claude-at");
        assert_eq!(creds["claudeAiOauth"]["refreshToken"], "claude-rt");
        assert_eq!(creds["claudeAiOauth"]["subscriptionType"], "max");
        assert_eq!(
            creds["claudeAiOauth"]["rateLimitTier"],
            "default_claude_max_20x"
        );

        let cfg: Value =
            serde_json::from_slice(&std::fs::read(dir.join(".claude.json")).unwrap()).unwrap();
        assert_eq!(cfg["hasCompletedOnboarding"], true);
        assert_eq!(cfg["oauthAccount"]["emailAddress"], "alex@steery.dev");
        assert_eq!(cfg["oauthAccount"]["organizationName"], "Steery");

        // Verify state mismatch is rejected cleanly.
        let bad_server = CallbackServer::bind(0).await.unwrap();
        let bad_port = bad_server.v4.local_addr().unwrap().port();
        let bad_redirect = format!("http://localhost:{bad_port}{CLAUDE_CALLBACK_PATH}");
        let (tx2, rx2) = tokio::sync::oneshot::channel::<String>();
        let tx2 = Mutex::new(Some(tx2));
        let bad_task = tokio::spawn({
            let dir = dir.clone();
            async move {
                login_claude_with(
                    &dir,
                    &bad_server,
                    &bad_redirect,
                    &token_url,
                    None,
                    Duration::from_secs(10),
                    move |u| {
                        if let Some(sender) = tx2.lock().unwrap().take() {
                            let _ = sender.send(u.to_owned());
                        }
                    },
                )
                .await
            }
        });
        let _ = rx2.await.unwrap();
        let bad_resp = send_get(
            bad_port,
            &format!("{CLAUDE_CALLBACK_PATH}?code=abc&state=wrong"),
        )
        .await;
        assert!(bad_resp.starts_with("HTTP/1.1 400"), "{bad_resp}");
        let err = bad_task.await.unwrap().unwrap_err();
        assert!(err.contains("state mismatch"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_browser_opener_handles_unset_path_bare_and_suppressed_browser() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("steery-browser-opener-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        let fake_true = bin.join("true");
        std::fs::write(&fake_true, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_true, std::fs::Permissions::from_mode(0o755)).unwrap();

        let bare_exec = bin.join("steery-fake-browser");
        std::fs::write(&bare_exec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&bare_exec, std::fs::Permissions::from_mode(0o755)).unwrap();

        let non_exec = bin.join("not-executable");
        std::fs::write(&non_exec, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();

        let fake_xdg = bin.join("xdg-open");
        std::fs::write(&fake_xdg, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_xdg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let path = bin.as_os_str();

        // 1. Unset BROWSER falls back to platform default (/usr/bin/open on macOS, xdg-open on Linux).
        let unset = resolve_browser_opener(None, Some(path));
        if cfg!(target_os = "macos") {
            assert_eq!(unset, Some(PathBuf::from("/usr/bin/open")));
        } else {
            assert_eq!(unset, Some(fake_xdg.clone()));
        }

        // 2. BROWSER=true resolves via PATH (never falling back to /usr/bin/open or xdg-open).
        assert_eq!(
            resolve_browser_opener(Some(OsStr::new("true")), Some(path)),
            Some(fake_true.clone())
        );
        let sys_path = std::env::var_os("PATH");
        let sys_true = resolve_browser_opener(Some(OsStr::new("true")), sys_path.as_deref());
        assert!(
            sys_true
                .as_deref()
                .is_some_and(|p| p.file_name() == Some(OsStr::new("true"))),
            "BROWSER=true should resolve to a `true` binary on system PATH, got {sys_true:?}"
        );

        // 3. Explicit path BROWSER=/usr/bin/true (or explicit executable path) resolves directly, even with no PATH.
        assert_eq!(
            resolve_browser_opener(Some(fake_true.as_os_str()), None),
            Some(fake_true.clone())
        );
        if Path::new("/usr/bin/true").is_file() {
            assert_eq!(
                resolve_browser_opener(Some(OsStr::new("/usr/bin/true")), None),
                Some(PathBuf::from("/usr/bin/true"))
            );
        }

        // 4. Bare PATH executable resolves via PATH.
        assert_eq!(
            resolve_browser_opener(Some(OsStr::new("steery-fake-browser")), Some(path)),
            Some(bare_exec)
        );

        // 5. Explicitly set empty BROWSER='' suppresses opening (never falls back).
        assert_eq!(
            resolve_browser_opener(Some(OsStr::new("")), Some(path)),
            None
        );

        // 6. Explicitly set unresolvable bare name, missing path, or non-executable file suppresses opening (never falls back).
        assert_eq!(
            resolve_browser_opener(Some(OsStr::new("no-such-steery-browser")), Some(path)),
            None
        );
        assert_eq!(
            resolve_browser_opener(Some(OsStr::new("/no/such/steery/browser")), Some(path)),
            None
        );
        assert_eq!(
            resolve_browser_opener(Some(non_exec.as_os_str()), Some(path)),
            None
        );
        assert_eq!(
            resolve_browser_opener(Some(OsStr::new("not-executable")), Some(path)),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
