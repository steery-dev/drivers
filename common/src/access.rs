//! Whose road a harness reaches a model by (protocol 24, a Model's `access`; PROTOCOL.md
//! §4.2), where a driver knows the road by the service's provider id in its harness or by
//! the address its harness sends turns to. Each value says how the road relates to the
//! company that made the model: the maker's own service is `maker`, a service of another
//! company that resells or routes the model is `third_party` even at an address the person
//! typed, and any other address the person named is `configured` (their own gateway, a local
//! proxy). One table ([`SERVICES`]) holds each known service's provider ids and hosts.

use steery_sdk::wire::harness::Access;

/// Whether Google made `model`, an id as a harness spells it, its provider before a `/` or
/// not, in any case: Gemini and Gemma. Google's own services (the Gemini API, Vertex AI,
/// Antigravity) are its maker's road; for any other model they are another company's.
pub fn google_made(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    ["gemini", "gemma"].iter().any(|family| id.starts_with(family))
}

/// Whose road the service that a harness names `provider` is, for a model that Google made
/// where `google` ([`google_made`]); none where [`SERVICES`] does not name it.
pub fn of_provider(provider: &str, google: bool) -> Option<Access> {
    SERVICES
        .iter()
        .find(|service| service.providers.contains(&provider))
        .map(|service| service.road.access(google))
}

/// Whose road the address `address` is, for a model that Google made where `google`: the
/// road of the service in [`SERVICES`] that serves its host, else the person's own. None
/// where `address` names no host.
pub fn at(address: &str, google: bool) -> Option<Access> {
    let host = host(address)?;
    Some(
        SERVICES
            .iter()
            .find(|service| service.hosts.iter().any(|pattern| serves(&host, pattern)))
            .map_or(Access::Configured, |service| service.road.access(google)),
    )
}

/// How a service relates to the makers of the models it serves.
#[derive(Clone, Copy)]
enum Road {
    /// A maker's own, serving its own models alone.
    Maker,
    /// Google's: its maker's own for a model Google made, another company's for the rest.
    Google,
    /// Another company's, which resells or routes other makers' models.
    Reseller,
}

impl Road {
    fn access(self, google: bool) -> Access {
        match (self, google) {
            (Road::Maker, _) | (Road::Google, true) => Access::Maker,
            (Road::Google, false) | (Road::Reseller, _) => Access::ThirdParty,
        }
    }
}

/// A service that harnesses reach models by: its provider ids as omp and pi name it, and
/// its hosts. A host is a domain that also covers its subdomains; `bedrock*.amazonaws.com`
/// covers only hosts whose first label starts with `bedrock`, not every host on AWS, which
/// may be the person's own gateway.
struct Service {
    providers: &'static [&'static str],
    hosts: &'static [&'static str],
    road: Road,
}

/// Every service whose road a driver knows.
const SERVICES: [Service; 12] = [
    Service {
        providers: &["anthropic"],
        hosts: &["anthropic.com"],
        road: Road::Maker,
    },
    Service {
        providers: &["openai", "openai-codex"],
        hosts: &["openai.com", "chatgpt.com"],
        road: Road::Maker,
    },
    Service {
        providers: &["xai"],
        hosts: &["x.ai"],
        road: Road::Maker,
    },
    Service {
        providers: &["deepseek"],
        hosts: &["deepseek.com"],
        road: Road::Maker,
    },
    Service {
        providers: &["mistral"],
        hosts: &["mistral.ai"],
        road: Road::Maker,
    },
    // The Gemini API, Gemini CLI's sign-in, Vertex AI (`<region>-aiplatform.googleapis.com`)
    // and Antigravity (`cloudcode-pa.googleapis.com`).
    Service {
        providers: &[
            "google",
            "google-gemini-cli",
            "google-vertex",
            "google-antigravity",
        ],
        hosts: &["googleapis.com"],
        road: Road::Google,
    },
    Service {
        providers: &["openrouter"],
        hosts: &["openrouter.ai"],
        road: Road::Reseller,
    },
    Service {
        providers: &["github-copilot"],
        hosts: &["githubcopilot.com"],
        road: Road::Reseller,
    },
    Service {
        providers: &["cursor"],
        hosts: &["cursor.com", "cursor.sh"],
        road: Road::Reseller,
    },
    Service {
        providers: &["amazon-bedrock"],
        hosts: &["bedrock*.amazonaws.com"],
        road: Road::Reseller,
    },
    // Azure OpenAI and Azure AI Foundry.
    Service {
        providers: &["azure-openai-responses"],
        hosts: &["azure.com"],
        road: Road::Reseller,
    },
    Service {
        providers: &["vercel-ai-gateway"],
        hosts: &["ai-gateway.vercel.sh"],
        road: Road::Reseller,
    },
];

/// Whether `host` is one that `pattern` ([`Service`]'s hosts) covers.
fn serves(host: &str, pattern: &str) -> bool {
    match pattern.split_once("*.") {
        Some((label, domain)) => {
            host.starts_with(label) && host.ends_with(&format!(".{domain}"))
        }
        None => host == pattern || host.ends_with(&format!(".{pattern}")),
    }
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
