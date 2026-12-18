//! Non-secret account and plan display metadata for encrypted AI bundles (`<driver> bundle-probe`).
//!
//! Unlike `capacity` (which hashes accounts for workspace compute-pool routing telemetry and never
//! carries emails), `bundle-probe` runs locally inside a single bundle's isolated overlay and emits
//! only display metadata and counted quota windows for the owner's Settings list.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use steery_sdk::start::Stdio;
use steery_sdk::wire::harness::QuotaGroup;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Bound for a local CLI identity probe inside an isolated overlay.
pub const PROBE_WITHIN: Duration = Duration::from_secs(8);

/// Safe display metadata emitted as JSON by `<driver> bundle-probe`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleProbe {
    pub account: Option<String>,
    pub org: Option<String>,
    pub plan: Option<String>,
    pub buckets: Vec<BundleQuotaBucket>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleQuotaBucket {
    pub id: String,
    pub label: String,
    pub remaining_pct: u8,
    pub resets_at: Option<String>,
}

impl BundleProbe {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        for (key, field) in [
            ("account", &self.account),
            ("org", &self.org),
            ("plan", &self.plan),
        ] {
            if let Some(value) = field {
                obj.insert(key.into(), Value::String(value.clone()));
            }
        }
        if !self.buckets.is_empty() {
            let buckets = self.buckets.iter().map(|bucket| {
                let mut value = json!({
                    "id": bucket.id,
                    "label": bucket.label,
                    "remaining_pct": bucket.remaining_pct,
                });
                if let Some(reset) = &bucket.resets_at {
                    value["resets_at"] = Value::String(reset.clone());
                }
                value
            });
            obj.insert("buckets".into(), Value::Array(buckets.collect()));
        }
        Value::Object(obj)
    }

    /// Use the same counted windows as the driver's quota report, never its account id.
    pub fn add_quota_group(&mut self, group: QuotaGroup) {
        let Some(name) = sanitize(&group.group) else {
            return;
        };
        for window in group.windows {
            let Some(id) = sanitize(&window.id) else {
                continue;
            };
            let label = match id.as_str() {
                "5h" => "5-hour",
                "weekly" => "Weekly",
                "daily" => "Daily",
                "monthly" => "Monthly",
                _ => &id,
            };
            self.buckets.push(BundleQuotaBucket {
                id: format!("{name}:{id}"),
                label: format!("{name} {label}"),
                remaining_pct: window.left_pct,
                resets_at: window
                    .resets_at
                    .and_then(|ms| i64::try_from(ms).ok())
                    .and_then(DateTime::from_timestamp_millis)
                    .map(utc),
            });
        }
    }

    fn remove_secret(&mut self, secret: &str) {
        for field in [&mut self.account, &mut self.org, &mut self.plan] {
            if field.as_ref().is_some_and(|s| s.contains(secret)) {
                *field = None;
            }
        }
    }
}

fn utc(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

const MAX_BODY: usize = 256 * 1024;

/// The caller supplies a fixed provider URL. Never follow redirects or load a user's curlrc.
async fn https_json(url: &'static str, headers: &[(&str, &str)]) -> Option<Value> {
    if !url.starts_with("https://") {
        return None;
    }
    let config = crate::gateway::config(url, headers)?;
    let curl = crate::program::on_path("curl")?;
    tokio::time::timeout(Duration::from_secs(6), async {
        let mut child = crate::program::helper(&curl)
            .args(["--disable", "--globoff", "--proto", "=https"])
            .args(["-sS", "--max-time", "6", "-K", "-"])
            .args(["--write-out", "%{http_code}"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn_async()
            .ok()?;
        let mut stdin = child.stdin.take()?;
        stdin.write_all(config.as_bytes()).await.ok()?;
        drop(stdin);
        let mut bytes = Vec::new();
        // Three status bytes and one extra byte to detect oversized chunked bodies.
        child
            .stdout
            .take()?
            .take((MAX_BODY + 4) as u64)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        let response = parse_response(&bytes)?;
        child.wait().await.ok()?.success().then_some(response)
    })
    .await
    .ok()?
}

fn parse_response(bytes: &[u8]) -> Option<Value> {
    let (body, status) = bytes.split_at(bytes.len().checked_sub(3)?);
    if body.len() > MAX_BODY || !matches!(status, [b'2', b'0'..=b'9', b'0'..=b'9']) {
        return None;
    }
    serde_json::from_slice(body).ok()
}

/// Reject empty strings, control characters, URLs, oversized values, or strings that look like
/// raw credentials/tokens.
pub fn sanitize(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return None;
    }
    if trimmed.chars().any(char::is_control) || trimmed.contains("://") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("bearer ")
        || lower.split_whitespace().any(|word| {
            ["sk-", "ya29.", "ghp_", "gho_", "ghu_", "eyj"]
                .iter()
                .any(|prefix| word.starts_with(prefix))
        })
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Normalize raw provider subscription/plan codes into compact display labels.
pub fn normalize_plan(raw: &str) -> Option<String> {
    let clean = sanitize(raw)?;
    let normalized = match clean.to_ascii_lowercase().as_str() {
        "free" => "Free".to_owned(),
        "plus" => "Plus".to_owned(),
        "pro" => "Pro".to_owned(),
        "max" => "Max".to_owned(),
        "max_20x" | "default_claude_max_20x" => "Max 20x".to_owned(),
        "max_5x" | "default_claude_max_5x" => "Max 5x".to_owned(),
        "ultra" => "Ultra".to_owned(),
        "team" | "teams" => "Team".to_owned(),
        "enterprise" => "Enterprise".to_owned(),
        "business" => "Business".to_owned(),
        "api" | "api_key" | "api-key" => "API key".to_owned(),
        "google ai ultra" => "AI Ultra".to_owned(),
        "google ai pro" => "AI Pro".to_owned(),
        other if other.contains("max") => "Max".to_owned(),
        other if other.contains("ultra") => "Ultra".to_owned(),
        other if other.contains("enterprise") => "Enterprise".to_owned(),
        other if other.contains("team") => "Team".to_owned(),
        other if other.contains("plus") => "Plus".to_owned(),
        other if other.contains("pro") => "Pro".to_owned(),
        _ if clean.len() <= 32 => clean,
        _ => return None,
    };
    Some(normalized)
}

/// Decode the unverified JSON payload segment of a JWT (header.payload.signature) using std-only
/// RFC 4648 base64url decoding. Never reads the signature or verifies trust; used strictly to read
/// non-secret display claims (`email`, `chatgpt_plan_type`) from a local credential file.
pub fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = decode_base64url(payload)?;
    serde_json::from_slice(&bytes).ok()
}

fn decode_base64url(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    let mut out = Vec::with_capacity((trimmed.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for byte in trimmed.bytes() {
        let val: u32 = match byte {
            b'A'..=b'Z' => (byte - b'A') as u32,
            b'a'..=b'z' => (byte - b'a' + 26) as u32,
            b'0'..=b'9' => (byte - b'0' + 52) as u32,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

/// Parse `agy login --status` output (`Signed in as user@example.com (Google OAuth).`).
pub fn parse_antigravity_login_status(text: &str) -> BundleProbe {
    let account = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Signed in as ")?;
        let raw = rest
            .split(" (")
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_end_matches('.');
        sanitize(raw)
    });
    BundleProbe {
        account,
        ..BundleProbe::default()
    }
}

/// Parse `~/.gemini/google_accounts.json` (`{"active": "user@example.com"}`).
pub fn parse_gemini_accounts(text: &str) -> BundleProbe {
    let account = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("active").and_then(Value::as_str).and_then(sanitize));
    BundleProbe {
        account,
        ..BundleProbe::default()
    }
}

/// Parse `claude auth status --json`.
pub fn parse_claude_auth_status(value: &Value) -> BundleProbe {
    if value.get("loggedIn").and_then(Value::as_bool) != Some(true) {
        return BundleProbe::default();
    }
    let plan = ["planTier", "subscriptionType"]
        .into_iter()
        .find_map(|key| normalize_plan(value.get(key)?.as_str()?))
        .or_else(|| (value["authMethod"] == "api_key").then(|| "API key".into()));
    BundleProbe {
        account: value["email"].as_str().and_then(sanitize),
        org: value["orgName"].as_str().and_then(sanitize),
        plan,
        ..BundleProbe::default()
    }
}

/// Extract the OAuth access token and normalized plan tier from Claude Code credentials JSON
/// (`.credentials.json` or its isolated Keychain item). Never returns the token in `BundleProbe`.
pub fn parse_claude_credentials(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let credentials: Value = serde_json::from_slice(bytes).ok()?;
    let oauth = &credentials["claudeAiOauth"];
    let token = oauth["accessToken"]
        .as_str()
        .filter(|s| !s.is_empty())?
        .to_owned();
    let plan = ["rateLimitTier", "subscriptionType"]
        .into_iter()
        .find_map(|key| normalize_plan(oauth[key].as_str()?));
    Some((token, plan))
}

pub async fn claude_usage(probe: &mut BundleProbe, token: &str) {
    let bearer = format!("Bearer {token}");
    let headers = [
        ("Authorization", bearer.as_str()),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("Accept", "application/json"),
    ];
    let missing_identity =
        probe.account.is_none() || probe.org.is_none() || probe.plan.is_none();
    let (usage, profile) = tokio::join!(
        https_json("https://api.anthropic.com/api/oauth/usage", &headers),
        async {
            if missing_identity {
                https_json("https://api.anthropic.com/api/oauth/profile", &headers).await
            } else {
                None
            }
        }
    );
    if let Some(usage) = usage {
        apply_claude_usage(probe, &usage);
    }
    if let Some(profile) = profile {
        apply_claude_profile(probe, &profile);
    }
    probe.remove_secret(token);
}

fn apply_claude_profile(probe: &mut BundleProbe, profile: &Value) {
    if probe.account.is_none() {
        probe.account = [&profile["account"]["email"], &profile["email"]]
            .into_iter()
            .find_map(|email| sanitize(email.as_str()?));
    }
    if probe.org.is_none() {
        probe.org = profile["organization"]["name"].as_str().and_then(sanitize);
    }
    if probe.plan.is_none() {
        probe.plan = [
            &profile["organization"]["rate_limit_tier"],
            &profile["organization"]["organization_type"],
            &profile["organization"]["plan_display_name"],
        ]
        .into_iter()
        .find_map(|tier| normalize_plan(tier.as_str()?))
        .or_else(|| {
            if profile["account"]["has_claude_max"].as_bool() == Some(true) {
                Some("Max".into())
            } else if profile["account"]["has_claude_pro"].as_bool() == Some(true) {
                Some("Pro".into())
            } else {
                None
            }
        });
    }
}

fn apply_claude_usage(probe: &mut BundleProbe, usage: &Value) {
    for (key, id, label) in [
        ("five_hour", "anthropic:5h", "5-hour"),
        ("seven_day", "anthropic:7d", "Weekly"),
        ("seven_day_sonnet", "anthropic:7d-sonnet", "Sonnet weekly"),
        ("seven_day_opus", "anthropic:7d-opus", "Opus weekly"),
    ] {
        let window = &usage[key];
        let Some(used) = window["utilization"].as_f64() else {
            continue;
        };
        probe.buckets.push(BundleQuotaBucket {
            id: id.into(),
            label: label.into(),
            remaining_pct: (100.0 - used).round().clamp(0.0, 100.0) as u8,
            resets_at: window["resets_at"]
                .as_str()
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                .map(|time| utc(time.to_utc())),
        });
    }
}

/// Parse `$CODEX_HOME/auth.json` (JWT `tokens.id_token` claims or API key mode).
pub fn parse_codex_auth_json(value: &Value) -> BundleProbe {
    let mut probe = BundleProbe::default();
    if let Some(claims) = value
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .and_then(decode_jwt_payload)
    {
        probe.account = claims
            .get("email")
            .and_then(Value::as_str)
            .and_then(sanitize);
        let auth = &claims["https://api.openai.com/auth"];
        probe.plan = auth["chatgpt_plan_type"].as_str().and_then(normalize_plan);
        probe.org = auth["organizations"][0]["title"]
            .as_str()
            .and_then(sanitize);
    }
    if probe.plan.is_none() {
        let api_mode = value.get("auth_mode").and_then(Value::as_str) == Some("api_key");
        let has_key = value
            .get("OPENAI_API_KEY")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if api_mode || (probe.account.is_none() && has_key) {
            probe.plan = Some("API key".to_owned());
        }
    }
    probe
}

pub async fn codex_probe(auth: &Value) -> BundleProbe {
    let mut probe = parse_codex_auth_json(auth);
    let tokens = &auth["tokens"];
    let Some(token) = tokens["access_token"].as_str().filter(|s| !s.is_empty()) else {
        return probe;
    };
    let bearer = format!("Bearer {token}");
    let account = tokens["account_id"].as_str().unwrap_or_default();
    let headers = [
        ("Authorization", bearer.as_str()),
        ("Accept", "application/json"),
        ("ChatGPT-Account-Id", account),
    ];
    let headers = if account.is_empty() {
        &headers[..2]
    } else {
        &headers
    };
    if let Some(usage) = https_json("https://chatgpt.com/backend-api/wham/usage", headers).await {
        apply_codex_usage(&mut probe, &usage);
    }
    probe.remove_secret(token);
    probe
}

fn apply_codex_usage(probe: &mut BundleProbe, usage: &Value) {
    if probe.plan.is_none() {
        probe.plan = usage["plan_type"].as_str().and_then(normalize_plan);
    }
    for (window, id, fallback) in [
        (
            &usage["rate_limit"]["primary_window"],
            "openai:primary",
            "Primary",
        ),
        (
            &usage["rate_limit"]["secondary_window"],
            "openai:secondary",
            "Secondary",
        ),
        (
            &usage["code_review_rate_limit"]["primary_window"],
            "openai:code-review",
            "Code review",
        ),
    ] {
        let Some(used) = window["used_percent"].as_u64() else {
            continue;
        };
        let label = match window["limit_window_seconds"].as_u64() {
            _ if id == "openai:code-review" => fallback.into(),
            Some(seconds) if seconds.abs_diff(604_800) <= 60 => "Weekly".into(),
            Some(seconds) if seconds.abs_diff(18_000) <= 60 => "5-hour".into(),
            None | Some(0) => fallback.into(),
            Some(s) if s.is_multiple_of(86400) => format!("{}-day", s / 86400),
            Some(s) if s.is_multiple_of(3600) => format!("{}-hour", s / 3600),
            Some(s) if s.is_multiple_of(60) => format!("{}-minute", s / 60),
            Some(s) => format!("{s}-second"),
        };
        probe.buckets.push(BundleQuotaBucket {
            id: id.into(),
            label,
            remaining_pct: 100u8.saturating_sub(used.min(100) as u8),
            resets_at: window["reset_at"]
                .as_i64()
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                .map(utc),
        });
    }
}

/// Parse `omp usage --json` reports metadata for non-secret email and plan labels.
pub fn parse_omp_usage(value: &Value) -> BundleProbe {
    let Some(report) = omp_report(value) else {
        return BundleProbe::default();
    };
    let meta = &report["metadata"];
    let account = ["email", "accountEmail", "userEmail"]
        .into_iter()
        .find_map(|key| sanitize(meta[key].as_str()?));
    let plan = ["planType", "subscriptionType", "plan", "tier"]
        .into_iter()
        .find_map(|key| normalize_plan(meta[key].as_str()?));
    let org = meta["orgName"].as_str().and_then(sanitize).filter(|org| {
        !meta["planType"]
            .as_str()
            .is_some_and(|plan| org.eq_ignore_ascii_case(plan.trim()))
    });
    BundleProbe {
        account,
        org,
        plan,
        ..BundleProbe::default()
    }
}

/// Pick one report for both identity and usage. Never mix accounts across providers.
pub fn omp_report(value: &Value) -> Option<&Value> {
    let reports = value["reports"].as_array()?;
    reports
        .iter()
        .find(|row| row["metadata"].is_object())
        .or_else(|| reports.first())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_antigravity_login_status() {
        let probe =
            parse_antigravity_login_status("Signed in as aramium.com@gmail.com (Google OAuth).\n");
        assert_eq!(probe.account.as_deref(), Some("aramium.com@gmail.com"));
        assert_eq!(probe.plan, None);
        assert_eq!(
            parse_antigravity_login_status("Not signed in.\n"),
            BundleProbe::default()
        );
    }

    #[test]
    fn parses_gemini_accounts() {
        let probe = parse_gemini_accounts(r#"{"active":"user@gmail.com","old":[]}"#);
        assert_eq!(probe.account.as_deref(), Some("user@gmail.com"));
    }

    #[test]
    fn parses_claude_auth_status() {
        let probe = parse_claude_auth_status(&json!({
            "loggedIn": true,
            "authMethod": "claude.ai",
            "email": "alex@steery.dev",
            "subscriptionType": "max",
            "planTier": "default_claude_max_20x",
            "orgName": " Acme "
        }));
        assert_eq!(
            probe.to_json(),
            json!({
                "account": "alex@steery.dev", "org": "Acme", "plan": "Max 20x"
            })
        );

        assert_eq!(
            parse_claude_auth_status(&json!({"loggedIn": false, "email": "x@y.com"})),
            BundleProbe::default()
        );
    }

    #[test]
    fn parses_codex_jwt_and_api_key_fallback() {
        let payload = "eyJlbWFpbCI6ImFsZXhAc3RlZXJ5LmRldiIsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X3BsYW5fdHlwZSI6InRlYW0iLCJvcmdhbml6YXRpb25zIjpbeyJ0aXRsZSI6IkFjbWUifV19fQ";
        let jwt = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        let probe = parse_codex_auth_json(&json!({
            "auth_mode": "chatgpt",
            "tokens": { "id_token": jwt }
        }));
        assert_eq!(probe.account.as_deref(), Some("alex@steery.dev"));
        assert_eq!(probe.plan.as_deref(), Some("Team"));
        assert_eq!(probe.org.as_deref(), Some("Acme"));

        let api = parse_codex_auth_json(&json!({
            "auth_mode": "api_key",
            "OPENAI_API_KEY": "sk-test-secret"
        }));
        assert_eq!(api.account, None);
        assert_eq!(api.plan.as_deref(), Some("API key"));
    }

    #[test]
    fn parses_omp_usage_metadata() {
        let probe = parse_omp_usage(&json!({
            "reports": [{
                "provider": "openai-codex",
                "metadata": {
                    "email": "alex@steery.dev",
                    "planType": "plus",
                    "orgName": " Acme "
                }
            }]
        }));
        assert_eq!(probe.account.as_deref(), Some("alex@steery.dev"));
        assert_eq!(probe.plan.as_deref(), Some("Plus"));
        assert_eq!(probe.org.as_deref(), Some("Acme"));
        for org in ["", " Plus ", "sk-test"] {
            let probe = parse_omp_usage(&json!({"reports":[{"metadata":{
                "orgName":org, "planType":"plus"
            }}]}));
            assert_eq!(probe.org, None);
        }
    }

    #[test]
    fn normalizes_subscription_tiers() {
        for (code, expected) in [
            ("max_20x", "Max 20x"),
            ("default_claude_max_20x", "Max 20x"),
            ("max_5x", "Max 5x"),
            ("default_claude_max_5x", "Max 5x"),
            ("max", "Max"),
            ("pro", "Pro"),
            ("team", "Team"),
            ("plus", "Plus"),
            ("enterprise", "Enterprise"),
            ("ultra", "Ultra"),
            ("free", "Free"),
            ("api_key", "API key"),
        ] {
            assert_eq!(normalize_plan(code).as_deref(), Some(expected), "{code}");
        }
    }

    #[test]
    fn anthropic_profile_only_fills_missing_fields() {
        let mut probe = parse_claude_auth_status(&json!({"loggedIn":true,"orgName":"Local"}));
        assert_eq!(probe.account, None);
        apply_claude_profile(
            &mut probe,
            &json!({
                "account":{"email":" nested@example.org "}, "email":"alternate@example.org",
                "organization":{"name":"Remote"}
            }),
        );
        assert_eq!(
            probe.to_json(),
            json!({"account":"nested@example.org","org":"Local"})
        );
        let mut probe = BundleProbe::default();
        apply_claude_profile(
            &mut probe,
            &json!({
                "account":{"email":" "}, "email":"alternate@example.org",
                "organization":{"name":" Remote "}
            }),
        );
        assert_eq!(
            probe.to_json(),
            json!({"account":"alternate@example.org","org":"Remote"})
        );
        let mut with_plan = BundleProbe::default();
        apply_claude_profile(
            &mut with_plan,
            &json!({
                "account":{"email":"alex@example.org","has_claude_max":true},
                "organization":{"name":"Alex Org","rate_limit_tier":"default_claude_max_20x","organization_type":"claude_max"}
            }),
        );
        assert_eq!(
            with_plan.to_json(),
            json!({"account":"alex@example.org","org":"Alex Org","plan":"Max 20x"})
        );
        let creds = parse_claude_credentials(
            br#"{"claudeAiOauth":{"accessToken":"tok","subscriptionType":"max","rateLimitTier":"default_claude_max_20x"}}"#,
        )
        .unwrap();
        assert_eq!(creds.0, "tok");
        assert_eq!(creds.1.as_deref(), Some("Max 20x"));
    }

    #[test]
    fn anthropic_counts_only_valid_windows_and_normalizes_offsets() {
        let mut probe = BundleProbe::default();
        apply_claude_usage(
            &mut probe,
            &json!({
                "five_hour":{"utilization":18.5,"resets_at":"2026-03-10T09:00:00+02:00"},
                "seven_day":{"utilization":110,"resets_at":"sk-test"},
                "seven_day_sonnet":{"utilization":-1}, "seven_day_opus":{"utilization":34.9}
            }),
        );
        assert_eq!(
            probe.to_json(),
            json!({"buckets":[
                {"id":"anthropic:5h","label":"5-hour","remaining_pct":82,"resets_at":"2026-03-10T07:00:00Z"},
                {"id":"anthropic:7d","label":"Weekly","remaining_pct":0},
                {"id":"anthropic:7d-sonnet","label":"Sonnet weekly","remaining_pct":100},
                {"id":"anthropic:7d-opus","label":"Opus weekly","remaining_pct":65}
            ]})
        );
        let mut empty = BundleProbe::default();
        apply_claude_usage(
            &mut empty,
            &json!({"five_hour":{}, "seven_day":{"utilization":"bad"},
            "seven_day_sonnet":null,"seven_day_opus":null}),
        );
        assert_eq!(empty.to_json(), json!({}));
    }

    #[test]
    fn wham_windows_use_epoch_seconds_and_preserve_local_plan() {
        let mut probe = BundleProbe::default();
        apply_codex_usage(
            &mut probe,
            &json!({
                "plan_type":"plus", "rate_limit":{
                    "primary_window":{"used_percent":12,"limit_window_seconds":18000,"reset_at":1700000000},
                    "secondary_window":{"used_percent":300,"limit_window_seconds":604800,"reset_at":1735689600}
                },"code_review_rate_limit":{"primary_window":{"used_percent":0,"limit_window_seconds":604800}}
            }),
        );
        assert_eq!(
            probe.to_json(),
            json!({"plan":"Plus","buckets":[
                {"id":"openai:primary","label":"5-hour","remaining_pct":88,"resets_at":"2023-11-14T22:13:20Z"},
                {"id":"openai:secondary","label":"Weekly","remaining_pct":0,"resets_at":"2025-01-01T00:00:00Z"},
                {"id":"openai:code-review","label":"Code review","remaining_pct":100}
            ]})
        );
        let mut probe = BundleProbe {
            plan: Some("Team".into()),
            ..Default::default()
        };
        apply_codex_usage(
            &mut probe,
            &json!({"plan_type":"free","rate_limit":{
            "primary_window":{"used_percent":9,"limit_window_seconds":5400,"reset_at":i64::MAX},
            "secondary_window":null},"code_review_rate_limit":{"primary_window":null}}),
        );
        assert_eq!(
            probe.to_json(),
            json!({"plan":"Team","buckets":[
                {"id":"openai:primary","label":"90-minute","remaining_pct":91}
            ]})
        );
    }

    #[tokio::test]
    async fn rejects_unsafe_requests_and_non_success_or_oversized_responses() {
        assert!(https_json("http://example.invalid", &[]).await.is_none());
        assert!(
            https_json(
                "https://example.invalid",
                &[("Authorization", "x\nurl = malicious")]
            )
            .await
            .is_none()
        );
        assert_eq!(parse_response(b"{}200"), Some(json!({})));
        for bad in ["{}302", "{}401", "{}500", "", "bad200"] {
            assert_eq!(parse_response(bad.as_bytes()), None);
        }
        let mut body = vec![b' '; MAX_BODY - 2];
        body.extend_from_slice(b"{}200");
        assert_eq!(parse_response(&body), Some(json!({})));
        body.insert(0, b' ');
        assert_eq!(parse_response(&body), None);
    }

    #[test]
    fn no_raw_credentials_or_reflected_bearer_in_display_fields() {
        let mut probe = parse_claude_auth_status(&json!({
            "loggedIn":true,"email":"Bearer hidden", "orgName":"name sk-test",
            "planTier":"eyJhbGci.private.value", "accessToken":"opaque"
        }));
        apply_claude_profile(
            &mut probe,
            &json!({
                "account":{"email":"https://example.invalid"}, "organization":{"name":"Team opaque"}
            }),
        );
        probe.remove_secret("opaque");
        assert_eq!(probe.to_json(), json!({}));
        assert_eq!(
            parse_codex_auth_json(&json!({"tokens":{
                "id_token":"invalid", "access_token":"opaque", "refresh_token":"private"
            }}))
            .to_json(),
            json!({})
        );
    }

    #[test]
    fn sanitize_rejects_secrets_urls_and_controls() {
        assert_eq!(sanitize("sk-ant-12345"), None);
        assert_eq!(sanitize("eyJhbGciOiJSUzI1NiJ9"), None);
        assert_eq!(sanitize("ya29.a0AfH6"), None);
        assert_eq!(sanitize("https://evil.example/login"), None);
        assert_eq!(sanitize("bad\nline"), None);
        assert_eq!(
            sanitize("alex@steery.dev").as_deref(),
            Some("alex@steery.dev")
        );
    }
}
