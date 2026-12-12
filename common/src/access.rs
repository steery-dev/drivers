//! Whose road a harness reaches a model by (protocol 24, a Model's `access`; PROTOCOL.md
//! §4.2), where all a driver knows of the road is the address its harness sends turns to.
//! Each value says how the road relates to the company that made the model: the maker's own
//! service is `maker`, a service of another company that resells or routes the model is
//! `third_party` even at an address the person typed, and any other address the person
//! named is `configured` (their own gateway, a local proxy).

use steery_sdk::wire::harness::Access;

/// Whether Google made `model`, an id as a harness spells it, its provider before a `/` or
/// not: Gemini and Gemma. Google's own services (the Gemini API, Vertex AI, Antigravity) are
/// its maker's road; for any other model they are another company's.
pub fn google_made(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    ["gemini", "gemma"].iter().any(|family| id.starts_with(family))
}

/// Whose road the address `address` is for a model, Google's where `google` ([`google_made`]):
/// a service of another company ([`RESELLERS`]), Google's ([`GOOGLE`]), a maker's own
/// ([`OWNERS`]), else the person's own. None where `address` names no host.
pub fn at(address: &str, google: bool) -> Option<Access> {
    let host = host(address)?;
    let on = |suffix: &&str| host == *suffix || host.ends_with(&format!(".{suffix}"));
    Some(if RESELLERS.iter().any(on) || bedrock(&host) {
        Access::ThirdParty
    } else if GOOGLE.iter().any(on) {
        match google {
            true => Access::Maker,
            false => Access::ThirdParty,
        }
    } else if OWNERS.iter().any(on) {
        Access::Maker
    } else {
        Access::Configured
    })
}

/// The hosts of companies that resell or route other makers' models: OpenRouter, GitHub
/// Copilot, Cursor and Microsoft Azure (Azure OpenAI and Azure AI Foundry).
const RESELLERS: [&str; 5] = [
    "openrouter.ai",
    "githubcopilot.com",
    "cursor.sh",
    "cursor.com",
    "azure.com",
];

/// Google's hosts: the Gemini API, Vertex AI (`<region>-aiplatform.googleapis.com`) and
/// Antigravity's (`cloudcode-pa.googleapis.com`).
const GOOGLE: [&str; 1] = ["googleapis.com"];

/// The hosts of makers that serve their own models alone: Anthropic's and OpenAI's.
const OWNERS: [&str; 3] = ["anthropic.com", "openai.com", "chatgpt.com"];

/// Whether `host` is Amazon Bedrock's (`bedrock-runtime.<region>.amazonaws.com`), not any
/// other host on AWS, which may be the person's own gateway.
fn bedrock(host: &str) -> bool {
    host.ends_with(".amazonaws.com") && host.starts_with("bedrock")
}

/// The host of `address` (`https://user@Host:8443/v1`: `host`), lowercase; none where it
/// has no scheme or no host.
fn host(address: &str) -> Option<String> {
    let (_, rest) = address.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next()?,
        None => authority.split(':').next()?,
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}
