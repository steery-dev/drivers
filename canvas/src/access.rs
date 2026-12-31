//! The one home of model access (API.md §6.0, §6.1). The access is read once, from the
//! environment, and never falls back from one family to the other: a model whose name
//! starts with `gemini-` runs on Google, any other model on Anthropic ([`Family`]).
//!
//! Anthropic, from Claude Code's own variables, never falling back to another way:
//!
//! - `gateway`: `ANTHROPIC_BASE_URL` with `ANTHROPIC_AUTH_TOKEN` (sent as `Authorization:
//!   Bearer`) or `ANTHROPIC_API_KEY` (sent as `x-api-key`).
//! - `key`: `ANTHROPIC_API_KEY` alone, to `https://api.anthropic.com`.
//! - `plan`: neither, and `claude` on `PATH`: a plan signs in only inside Claude Code.
//! - `none`.
//!
//! Google, an API key alone: `GEMINI_API_KEY`, else `GOOGLE_API_KEY`, sent as
//! `x-goog-api-key` to `https://generativelanguage.googleapis.com`. `CANVAS_GEMINI_BASE_URL`
//! names another address for that API, as `ANTHROPIC_BASE_URL` does for Claude: the canvas's
//! tests stand a vendor in on loopback with it.
//!
//! The defaults of the roles ([`crate::models`]) follow the access here, in this order: an
//! Anthropic gateway or key runs Claude; else a Google key runs Gemini; else `claude` on
//! `PATH` (a plan) runs Claude; else none, and the sign-in notice. A key is given on purpose,
//! while `claude` on `PATH` is often only Claude Code, perhaps logged out, so a key outranks
//! it. A role's model variable still overrides, and its name picks the family.
//!
//! A gateway or a key streams one Messages call per message ([`crate::messages`]); a plan
//! runs one warm `claude` per drawer ([`crate::code`]); a Google key streams one
//! `streamGenerateContent` call per message ([`crate::gemini`]). Every way reads its stream
//! into the same text and tokens ([`Reading`], [`Usage`]), and a failed call says its kind,
//! its service and its own words ([`Failure`]).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value};
use steery_driver_common::access::Endpoint;
use steery_driver_common::reach::Proxies;
use steery_driver_common::{anthropic, claude};
use steery_sdk::wire::harness::{Access as RoadAccess, FailureKind};

use crate::{code, gemini, messages};

/// The notice where no source is here.
pub const NO_SIGN_IN: &str = "No sign-in for the canvas's models. Use one: set \
ANTHROPIC_API_KEY; or set ANTHROPIC_BASE_URL and ANTHROPIC_AUTH_TOKEN for a Claude gateway; or \
sign in to Claude Code with `claude auth login`; or set GEMINI_API_KEY (or GOOGLE_API_KEY) for \
Gemini.";
/// How long the check has.
pub const CHECK: Duration = Duration::from_secs(8);
/// A call that sends nothing back by then fails, in its service's words: never a silent hang.
pub const FIRST_BYTE: Duration = Duration::from_secs(20);
/// The service a plan's failure names.
pub const CLAUDE: &str = "claude";
/// The variables of a Google key, in the order they are read.
pub const GOOGLE_KEYS: [&str; 2] = ["GEMINI_API_KEY", "GOOGLE_API_KEY"];
/// The variable that names another address for the Gemini API.
const GOOGLE_BASE_URL: &str = "CANVAS_GEMINI_BASE_URL";
/// The service a failure names where no Google key is here.
pub const GEMINI: &str = "gemini";

/// The value of the variable `name`, trimmed, where it is not empty.
fn var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Who serves a model, by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Anthropic,
    Google,
}

impl Family {
    pub fn of(model: &str) -> Self {
        match model.starts_with("gemini-") {
            true => Self::Google,
            false => Self::Anthropic,
        }
    }

    /// The provider a model's record and its listing name.
    pub const fn provider(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Google => "google",
        }
    }
}

/// The person's access, read once: Anthropic's ways, the Google key, and the initialized home
/// directory used to read Claude Code's settings.
pub struct Access {
    pub claude: Source,
    pub google: Option<Google>,
    pub home: Option<PathBuf>,
}

/// A Google key: the base URL and the key, in its header.
#[derive(Clone)]
pub struct Google {
    pub base: String,
    key: String,
}

impl Google {
    /// The key of this process's environment.
    fn read() -> Option<Self> {
        GOOGLE_KEYS.iter().find_map(|name| var(name)).map(Self::new)
    }

    /// `key` at the address of this process's environment.
    pub fn new(key: String) -> Self {
        let base = var(GOOGLE_BASE_URL)
            .map(|base| base.trim_end_matches('/').to_owned())
            .filter(|base| !base.is_empty())
            .unwrap_or_else(|| steery_driver_common::access::GEMINI_API.to_owned());
        Self { base, key }
    }

    /// How a line names it.
    pub fn place(&self) -> String {
        format!("The Gemini API at {}", self.base)
    }

    /// `request` with the key in its header.
    pub fn authorize<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        request.header("x-goog-api-key", self.key.as_str())
    }

    /// The check: what Gemini made of the key. `GET <base>/v1beta/models` with the key within
    /// [`CHECK`].
    pub async fn tried(&self) -> gemini::Checked {
        let google = self.clone();
        tokio::task::spawn_blocking(move || gemini::check(&google))
            .await
            .unwrap_or_else(|e| gemini::Checked::Unchecked(format!("the sign-in check failed: {e}")))
    }
}

impl Access {
    /// The access of this process's environment for `home`.
    pub fn read(home: &Path) -> Self {
        Self {
            claude: Source::read(home),
            google: Google::read(),
            home: Some(home.to_path_buf()),
        }
    }

    /// Whether an Anthropic gateway or key is here: it outranks a Google key for the defaults.
    pub fn direct(&self) -> bool {
        matches!(self.claude, Source::Direct(_))
    }

    /// Where calls of `model` go, as a failure names it: its base URL ([`Self::base`]), else
    /// `claude` or `gemini`.
    pub fn service(&self, model: &str) -> &str {
        self.base(model).unwrap_or(match Family::of(model) {
            Family::Anthropic => CLAUDE,
            Family::Google => GEMINI,
        })
    }

    /// Claude Code's settings for the person's initialized home, shared by [`Self::road`] and
    /// [`Self::road_access`].
    fn claude_settings(&self) -> Option<claude::Settings> {
        self.home
            .as_deref()
            .and_then(|home| claude::root(home).ok())
            .and_then(|root| claude::Settings::read(&root, &claude::managed_files()))
    }

    /// The endpoint that calls of `model` go to, and the proxy variables they go through: its
    /// base URL ([`Self::base`]) from this process's environment; on a plan, Claude Code's own
    /// road ([`claude::Settings`]). None with no access, or where Claude Code's settings are
    /// unreadable.
    pub fn road(&self, model: &str) -> (Option<Endpoint>, Proxies) {
        if let Some(base) = self.base(model) {
            return (steery_driver_common::access::endpoint(base), Proxies::new());
        }
        let (Family::Anthropic, Source::Plan(_)) = (Family::of(model), &self.claude) else {
            return (None, Proxies::new());
        };
        match self.claude_settings() {
            Some(settings) => (settings.road().endpoint(), settings.proxies()),
            None => (None, Proxies::new()),
        }
    }

    /// The base URL that calls of `model` go to; none on a plan, which Claude Code calls,
    /// and with no access.
    pub fn base(&self, model: &str) -> Option<&str> {
        match Family::of(model) {
            Family::Anthropic => match &self.claude {
                Source::Direct(direct) => Some(&direct.base),
                Source::Plan(_) | Source::None => None,
            },
            Family::Google => self.google.as_ref().map(|google| google.base.as_str()),
        }
    }

    /// Whose road calls of `model` take, for Steery's `runs_own` check (protocol 26):
    /// delegates Claude plans to [`claude::Road::access`] and Google keys to
    /// [`steery_driver_common::access::at`] so plain plans report `Maker`, Bedrock/Vertex
    /// report `ThirdParty`, and custom gateways report `Configured`. `None` when unsigned.
    pub fn road_access(&self, model: &str) -> Option<RoadAccess> {
        let settings = match (Family::of(model), &self.claude) {
            (Family::Anthropic, Source::Plan(_)) => self.claude_settings(),
            _ => None,
        };
        self.road_access_with(model, settings.as_ref())
    }

    fn road_access_with(
        &self,
        model: &str,
        claude_settings: Option<&claude::Settings>,
    ) -> Option<RoadAccess> {
        match Family::of(model) {
            Family::Google => self
                .google
                .as_ref()
                .and_then(|google| steery_driver_common::access::at(&google.base, true)),
            Family::Anthropic => match &self.claude {
                Source::Direct(direct) if direct.gateway => {
                    steery_driver_common::access::at(&direct.base, false)
                        .or(Some(RoadAccess::Configured))
                }
                Source::Direct(_) => Some(RoadAccess::Maker),
                Source::Plan(_) => claude_settings
                    .map_or(Some(RoadAccess::Maker), |settings| settings.road().access()),
                Source::None => None,
            },
        }
    }

    /// The check of the access that serves `model`: none where it answers, else the notice.
    pub async fn check(&self, model: &str) -> Option<String> {
        match Family::of(model) {
            Family::Anthropic => self.claude.check().await,
            Family::Google => match &self.google {
                Some(google) => match google.tried().await {
                    gemini::Checked::Taken => None,
                    gemini::Checked::Refused(notice) | gemini::Checked::Unchecked(notice) => {
                        Some(notice)
                    }
                },
                None => Some(NO_SIGN_IN.into()),
            },
        }
    }
}

/// Where the person's Claude comes from.
pub enum Source {
    Direct(Direct),
    Plan(PathBuf),
    None,
}

/// A gateway or a key: the base URL and the key, in its header.
#[derive(Clone)]
pub struct Direct {
    gateway: bool,
    pub base: String,
    bearer: bool,
    key: String,
}

impl Source {
    /// The source of this process's environment for `home`.
    pub fn read(home: &Path) -> Self {
        let base = var(claude::BASE_URL)
            .map(|base| base.trim_end_matches('/').to_owned())
            .filter(|base| !base.is_empty());
        let token = var(claude::AUTH_TOKEN);
        let key = var(anthropic::VARIABLE);
        let direct = match (base, token, key) {
            (Some(base), Some(token), _) => Some((true, base, true, token)),
            (Some(base), None, Some(key)) => Some((true, base, false, key)),
            (None, _, Some(key)) => Some((false, anthropic::API.to_owned(), false, key)),
            _ => None,
        };
        match direct {
            Some((gateway, base, bearer, key)) => Self::Direct(Direct {
                gateway,
                base,
                bearer,
                key,
            }),
            None => crate::home::claude(home).map_or(Self::None, Self::Plan),
        }
    }

    /// The check: none where Claude answers, else the notice in plain words. A gateway or a
    /// key: `GET <base>/v1/models` with the key within [`CHECK`]; a plan: `claude auth
    /// status` says `loggedIn`.
    pub async fn check(&self) -> Option<String> {
        match self {
            Self::None => Some(NO_SIGN_IN.into()),
            Self::Plan(claude) => (!code::signed_in(claude).await).then(|| NO_SIGN_IN.into()),
            Self::Direct(direct) => {
                let direct = direct.clone();
                tokio::task::spawn_blocking(move || messages::check(&direct))
                    .await
                    .unwrap_or_else(|e| Some(format!("the sign-in check failed: {e}")))
            }
        }
    }
}

impl Direct {
    /// An Anthropic key to the Claude API, for the tests of the defaults.
    #[cfg(test)]
    pub fn key(key: String) -> Self {
        Self {
            gateway: false,
            base: anthropic::API.to_owned(),
            bearer: false,
            key,
        }
    }

    /// How a line names it.
    pub fn place(&self) -> String {
        match self.gateway {
            true => format!("Your Claude gateway at {}", self.base),
            false => format!("The Claude API at {}", self.base),
        }
    }

    /// `request` with the key in its header.
    pub fn authorize<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match self.bearer {
            true => request.header("authorization", format!("Bearer {}", self.key)),
            false => request.header("x-api-key", self.key.as_str()),
        }
    }
}

/// A failed Claude call: its kind, its service (a base URL, or `claude`), and its words.
#[derive(Debug, Clone)]
pub struct Failure {
    pub kind: FailureKind,
    pub service: String,
    pub line: String,
}

impl Failure {
    pub fn other(service: &str, line: String) -> Self {
        Self {
            kind: FailureKind::Other,
            service: service.to_owned(),
            line,
        }
    }
}

/// The kind from the HTTP status, else from the words: Claude Code says only words.
pub fn kind_of(status: Option<u16>, words: &str) -> FailureKind {
    let words = words.to_lowercase();
    let any = |needles: &[&str]| needles.iter().any(|needle| words.contains(needle));
    if matches!(status, Some(401 | 403))
        || number(&words, "401")
        || number(&words, "403")
        || any(&["authenticat", "/login", "not logged in", "oauth", "invalid api key"])
    {
        return FailureKind::SignIn;
    }
    if status == Some(429)
        || number(&words, "429")
        || rate_limit(&words)
        || any(&["usage limit", "limit reached"])
    {
        return FailureKind::RateLimit;
    }
    if any(&[
        "prompt is too long",
        "context window",
        "context length",
        "too many tokens",
        "too many input tokens",
    ]) {
        return FailureKind::ContextFull;
    }
    FailureKind::Other
}

/// Whether `digits` stand as a word of their own in `text`.
fn number(text: &str, digits: &str) -> bool {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    text.match_indices(digits).any(|(at, _)| {
        !word(text[..at].chars().next_back()) && !word(text[at + digits.len()..].chars().next())
    })
}

/// `rate`, at most one character, then `limit`.
fn rate_limit(text: &str) -> bool {
    text.match_indices("rate").any(|(at, _)| {
        let rest = &text[at + 4..];
        rest.starts_with("limit")
            || rest
                .chars()
                .next()
                .is_some_and(|c| rest[c.len_utf8()..].starts_with("limit"))
    })
}

/// An error answer in the API's own words: its `error.message` (or `error`, where a gateway
/// sends a string), else its text, else the status's reason.
pub fn api_words(body: &str, reason: Option<&str>) -> String {
    let text = body.trim();
    let said = serde_json::from_str::<Value>(text).ok().and_then(|json| {
        let error = json.get("error")?;
        error
            .as_str()
            .or_else(|| error.get("message")?.as_str())
            .map(str::to_owned)
    });
    let words = said.unwrap_or_else(|| text.to_owned());
    let words = match words.is_empty() {
        true => reason.unwrap_or("no words").to_owned(),
        false => words,
    };
    let cut: String = words.chars().take(300).collect();
    format!(
        "{}.",
        cut.trim_end_matches(|c: char| c == '.' || c.is_whitespace())
    )
}

/// One model call's tokens. `input` counts every input token, cached or not; `cached` is the
/// part read from the cache.
#[derive(Debug, Clone, Copy)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}

/// The stream events of one call, read in order: with the Messages API's, its text (a newline
/// between text blocks), and at its stop the usage (the same events arrive directly and inside
/// Claude Code's `stream_event`); with Gemini's chunks, its text, and the usage its last chunk
/// said.
pub struct Reading {
    service: String,
    blocks: u32,
    usage: Map<String, Value>,
    pub spent: Option<Usage>,
}

impl Reading {
    pub fn new(service: &str) -> Self {
        Self {
            service: service.to_owned(),
            blocks: 0,
            usage: Map::new(),
            spent: None,
        }
    }

    /// One event: its text to `text`; a stream's `error` is the call's failure.
    pub fn event(&mut self, event: &Value, text: &mut dyn FnMut(&str)) -> Result<(), Failure> {
        let merge = |usage: &mut Map<String, Value>, more: &Value| {
            if let Some(more) = more.as_object() {
                usage.extend(more.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        };
        match event["type"].as_str() {
            Some("message_start") => merge(&mut self.usage, &event["message"]["usage"]),
            Some("content_block_start") if event["content_block"]["type"] == "text" => {
                if self.blocks > 0 {
                    text("\n");
                }
                self.blocks += 1;
            }
            Some("content_block_delta") if event["delta"]["type"] == "text_delta" => {
                if let Some(delta) = event["delta"]["text"].as_str()
                    && !delta.is_empty()
                {
                    text(delta);
                }
            }
            Some("message_delta") => merge(&mut self.usage, &event["usage"]),
            Some("message_stop") => {
                let n = |key: &str| self.usage.get(key).and_then(Value::as_u64).unwrap_or(0);
                self.spent = Some(Usage {
                    input: n("input_tokens")
                        + n("cache_creation_input_tokens")
                        + n("cache_read_input_tokens"),
                    cached: n("cache_read_input_tokens"),
                    output: n("output_tokens"),
                });
            }
            Some("error") => {
                let words = event["error"]["message"]
                    .as_str()
                    .unwrap_or("the stream failed");
                let kind = match event["error"]["type"].as_str() {
                    Some("authentication_error" | "permission_error") => FailureKind::SignIn,
                    Some("rate_limit_error") => FailureKind::RateLimit,
                    _ => kind_of(None, words),
                };
                return Err(Failure {
                    kind,
                    service: self.service.clone(),
                    line: words.to_owned(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// One chunk of Gemini's stream: its text to `text` and any Gemini thinking summaries
    /// (`thought: true`) to `thought`; the usage its `usageMetadata` says so far, which counts
    /// what the call has used up to this chunk. A stream's `error`, or a prompt Gemini blocked,
    /// is the call's failure.
    pub fn chunk(
        &mut self,
        chunk: &Value,
        text: &mut dyn FnMut(&str),
        thought: &mut dyn FnMut(&str),
    ) -> Result<(), Failure> {
        if chunk["error"].is_object() {
            let error = &chunk["error"];
            let words = error["message"].as_str().unwrap_or("the stream failed");
            let code = error["code"].as_u64().and_then(|code| u16::try_from(code).ok());
            return Err(Failure {
                kind: gemini::kind(code, error["status"].as_str(), words),
                service: self.service.clone(),
                line: words.to_owned(),
            });
        }
        if let Some(reason) = chunk["promptFeedback"]["blockReason"].as_str()
            && reason != "BLOCK_REASON_UNSPECIFIED"
        {
            return Err(Failure::other(
                &self.service,
                format!("Gemini blocked the prompt: {reason}."),
            ));
        }
        for part in chunk["candidates"][0]["content"]["parts"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(delta) = part["text"].as_str()
                && !delta.is_empty()
            {
                if part["thought"] == true {
                    thought(delta);
                } else {
                    text(delta);
                }
            }
        }
        if let Some(usage) = chunk["usageMetadata"].as_object() {
            let n = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
            // The prompt's count includes the cached part; the thoughts are output, and billed
            // as output.
            self.spent = Some(Usage {
                input: n("promptTokenCount"),
                cached: n("cachedContentTokenCount"),
                output: n("candidatesTokenCount") + n("thoughtsTokenCount"),
            });
        }
        Ok(())
    }
}

/// One drawer's line to its model: a streamed Messages call per message on a gateway or a key;
/// on a plan, its own warm `claude`, started as the line opens; a streamed Gemini call per
/// message on a Google key.
pub enum Line {
    Direct {
        direct: Direct,
        model: String,
        system: &'static str,
    },
    Plan(Box<code::Code>),
    Google {
        google: Google,
        model: String,
        system: &'static str,
    },
}

impl Line {
    /// The line of the drawer whose model and prompt these are, in `cwd`. The model's family
    /// picks the access: a family with none fails with the sign-in notice.
    pub fn open(
        access: &Access,
        model: String,
        system: &'static str,
        cwd: &std::path::Path,
    ) -> Result<Self, Failure> {
        match Family::of(&model) {
            Family::Anthropic => match &access.claude {
                Source::Direct(direct) => Ok(Self::Direct {
                    direct: direct.clone(),
                    model,
                    system,
                }),
                Source::Plan(claude) => code::Code::start(claude, &model, system, cwd)
                    .map(|code| Self::Plan(Box::new(code))),
                Source::None => Err(Failure {
                    kind: FailureKind::SignIn,
                    service: CLAUDE.into(),
                    line: NO_SIGN_IN.into(),
                }),
            },
            Family::Google => match &access.google {
                Some(google) => Ok(Self::Google {
                    google: google.clone(),
                    model,
                    system,
                }),
                None => Err(Failure {
                    kind: FailureKind::SignIn,
                    service: GEMINI.into(),
                    line: NO_SIGN_IN.into(),
                }),
            },
        }
    }

    /// One message: its text to `text` and any Gemini thinking text to `thought` as it
    /// streams; the call's tokens, where it said them. Claude lines keep thinking disabled.
    pub async fn ask(
        &mut self,
        message: &str,
        text: &mut dyn FnMut(&str),
        thought: &mut dyn FnMut(&str),
    ) -> Result<Option<Usage>, Failure> {
        match self {
            Self::Direct {
                direct,
                model,
                system,
            } => messages::stream(direct, model, system, message, text).await,
            Self::Plan(code) => code.ask(message, text).await,
            Self::Google {
                google,
                model,
                system,
            } => gemini::stream(google, model, system, message, text, thought).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings_from(json_body: &str) -> claude::Settings {
        let dir = std::env::temp_dir().join(format!(
            "steery-canvas-access-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), json_body).unwrap();
        let settings = claude::Settings::read(&dir, &[]).expect("settings read");
        let _ = std::fs::remove_dir_all(&dir);
        settings
    }

    #[test]
    fn road_access_classifies_claude_plan_third_party_and_gemini_gateways() {
        let plan = Access {
            claude: Source::Plan(PathBuf::from("/usr/local/bin/claude")),
            google: None,
            home: None,
        };
        // Plain Claude Code plan (default api.anthropic.com) must report Maker, never Configured.
        let plain = settings_from(r#"{"env":{}}"#);
        assert_eq!(
            plan.road_access_with("claude-sonnet-5-6", Some(&plain)),
            Some(RoadAccess::Maker)
        );
        // Custom Anthropic gateway in Claude settings reports Configured.
        let custom = settings_from(r#"{"env":{"ANTHROPIC_BASE_URL":"https://gw.corp.internal"}}"#);
        assert_eq!(
            plan.road_access_with("claude-sonnet-5-6", Some(&custom)),
            Some(RoadAccess::Configured)
        );
        // Bedrock and Vertex report ThirdParty.
        let bedrock = settings_from(
            r#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"1","AWS_REGION":"us-east-1"}}"#,
        );
        assert_eq!(
            plan.road_access_with("claude-sonnet-5-6", Some(&bedrock)),
            Some(RoadAccess::ThirdParty)
        );
        let vertex = settings_from(
            r#"{"env":{"CLAUDE_CODE_USE_VERTEX":"1","CLOUD_ML_REGION":"global"}}"#,
        );
        assert_eq!(
            plan.road_access_with("claude-sonnet-5-6", Some(&vertex)),
            Some(RoadAccess::ThirdParty)
        );
        // OpenRouter in Claude settings reports ThirdParty.
        let openrouter =
            settings_from(r#"{"env":{"ANTHROPIC_BASE_URL":"https://openrouter.ai/api"}}"#);
        assert_eq!(
            plan.road_access_with("claude-sonnet-5-6", Some(&openrouter)),
            Some(RoadAccess::ThirdParty)
        );

        // Google direct API reports Maker; custom CANVAS_GEMINI_BASE_URL reports Configured.
        let google_maker = Access {
            claude: Source::None,
            google: Some(Google {
                base: steery_driver_common::access::GEMINI_API.to_owned(),
                key: "k".into(),
            }),
            home: None,
        };
        assert_eq!(
            google_maker.road_access("gemini-4-neon"),
            Some(RoadAccess::Maker)
        );
        let google_gw = Access {
            claude: Source::None,
            google: Some(Google {
                base: "https://gemini-proxy.internal".to_owned(),
                key: "k".into(),
            }),
            home: None,
        };
        assert_eq!(
            google_gw.road_access("gemini-4-neon"),
            Some(RoadAccess::Configured)
        );
    }

    #[test]
    fn claude_settings_uses_initialized_home_instead_of_env_home() {
        let home = std::env::temp_dir().join(format!(
            "steery-canvas-home-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let claude_dir = home.join(".claude");
        std::fs::create_dir_all(&claude_dir).unwrap();
        std::fs::write(
            claude_dir.join("settings.json"),
            r#"{"env":{"ANTHROPIC_BASE_URL":"https://gw.initialized.internal"}}"#,
        )
        .unwrap();
        let plan = Access {
            claude: Source::Plan(PathBuf::from("/usr/local/bin/claude")),
            google: None,
            home: Some(home.clone()),
        };
        assert_eq!(
            plan.road_access("claude-sonnet-5-6"),
            Some(RoadAccess::Configured)
        );
        let (endpoint, _) = plan.road("claude-sonnet-5-6");
        assert_eq!(
            endpoint.as_ref().map(ToString::to_string).as_deref(),
            Some("https://gw.initialized.internal:443")
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
