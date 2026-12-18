//! Non-secret account and plan display metadata for encrypted AI bundles (`<driver> bundle-probe`).
//!
//! Unlike `capacity` (which hashes accounts for workspace compute-pool routing telemetry and never
//! carries emails), `bundle-probe` runs locally inside a single bundle's isolated overlay and emits
//! only safe display strings (`account` and `plan`) for the owner's Settings list.

use std::time::Duration;

use serde_json::{Map, Value};

/// Bound for a local CLI identity probe inside an isolated overlay.
pub const PROBE_WITHIN: Duration = Duration::from_secs(8);

/// Safe display metadata emitted as JSON by `<driver> bundle-probe`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleProbe {
    pub account: Option<String>,
    pub plan: Option<String>,
}

impl BundleProbe {
    pub fn to_json(&self) -> Value {
        let mut obj = Map::new();
        if let Some(account) = &self.account {
            obj.insert("account".into(), Value::String(account.clone()));
        }
        if let Some(plan) = &self.plan {
            obj.insert("plan".into(), Value::String(plan.clone()));
        }
        Value::Object(obj)
    }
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
    if lower.starts_with("sk-")
        || lower.starts_with("bearer ")
        || lower.starts_with("ya29.")
        || lower.starts_with("ghp_")
        || lower.starts_with("gho_")
        || lower.starts_with("ghu_")
        || trimmed.starts_with("eyJ")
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
        plan: None,
    }
}

/// Parse `~/.gemini/google_accounts.json` (`{"active": "user@example.com"}`).
pub fn parse_gemini_accounts(text: &str) -> BundleProbe {
    let account = serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("active").and_then(Value::as_str).and_then(sanitize));
    BundleProbe {
        account,
        plan: None,
    }
}

/// Parse `claude auth status --json`.
pub fn parse_claude_auth_status(value: &Value) -> BundleProbe {
    if value.get("loggedIn").and_then(Value::as_bool) != Some(true) {
        return BundleProbe::default();
    }
    let account = value
        .get("email")
        .and_then(Value::as_str)
        .and_then(sanitize)
        .or_else(|| {
            value
                .get("orgName")
                .and_then(Value::as_str)
                .and_then(sanitize)
        });
    let plan = value
        .get("subscriptionType")
        .and_then(Value::as_str)
        .and_then(normalize_plan)
        .or_else(|| {
            value
                .get("planTier")
                .and_then(Value::as_str)
                .and_then(normalize_plan)
        })
        .or_else(|| {
            (value.get("authMethod").and_then(Value::as_str) == Some("api_key"))
                .then(|| "API key".to_owned())
        });
    BundleProbe { account, plan }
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
        probe.plan = claims
            .get("https://api.openai.com/auth")
            .and_then(|auth| auth.get("chatgpt_plan_type"))
            .and_then(Value::as_str)
            .and_then(normalize_plan);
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

/// Parse `omp usage --json` reports metadata for non-secret email and plan labels.
pub fn parse_omp_usage(value: &Value) -> BundleProbe {
    let Some(reports) = value.get("reports").and_then(Value::as_array) else {
        return BundleProbe::default();
    };
    let mut account = None;
    let mut plan = None;
    for report in reports {
        let Some(meta) = report.get("metadata").and_then(Value::as_object) else {
            continue;
        };
        if account.is_none() {
            account = ["email", "accountEmail", "userEmail"]
                .iter()
                .find_map(|k| meta.get(*k).and_then(Value::as_str).and_then(sanitize));
        }
        if plan.is_none() {
            plan = ["planType", "subscriptionType", "plan", "tier"]
                .iter()
                .find_map(|k| {
                    meta.get(*k)
                        .and_then(Value::as_str)
                        .and_then(normalize_plan)
                });
        }
        if account.is_some() && plan.is_some() {
            break;
        }
    }
    BundleProbe { account, plan }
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
            "planTier": "default_claude_max_20x"
        }));
        assert_eq!(probe.account.as_deref(), Some("alex@steery.dev"));
        assert_eq!(probe.plan.as_deref(), Some("Max"));

        assert_eq!(
            parse_claude_auth_status(&json!({"loggedIn": false, "email": "x@y.com"})),
            BundleProbe::default()
        );
    }

    #[test]
    fn parses_codex_jwt_and_api_key_fallback() {
        // payload = {"email":"alex@steery.dev","https://api.openai.com/auth":{"chatgpt_plan_type":"team"}}
        // base64url(payload) without padding:
        let payload = "eyJlbWFpbCI6ImFsZXhAc3RlZXJ5LmRldiIsImh0dHBzOi8vYXBpLm9wZW5haS5jb20vYXV0aCI6eyJjaGF0Z3B0X3BsYW5fdHlwZSI6InRlYW0ifX0";
        let jwt = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
        let probe = parse_codex_auth_json(&json!({
            "auth_mode": "chatgpt",
            "tokens": { "id_token": jwt }
        }));
        assert_eq!(probe.account.as_deref(), Some("alex@steery.dev"));
        assert_eq!(probe.plan.as_deref(), Some("Team"));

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
                    "planType": "plus"
                }
            }]
        }));
        assert_eq!(probe.account.as_deref(), Some("alex@steery.dev"));
        assert_eq!(probe.plan.as_deref(), Some("Plus"));
    }

    #[test]
    fn sanitize_rejects_secrets_urls_and_controls() {
        assert_eq!(sanitize("sk-ant-12345"), None);
        assert_eq!(sanitize("eyJhbGciOiJSUzI1NiJ9"), None);
        assert_eq!(sanitize("ya29.a0AfH6"), None);
        assert_eq!(sanitize("https://evil.example/login"), None);
        assert_eq!(sanitize("bad\nline"), None);
        assert_eq!(sanitize("alex@steery.dev").as_deref(), Some("alex@steery.dev"));
    }
}
