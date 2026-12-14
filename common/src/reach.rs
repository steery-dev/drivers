//! Whether a harness reaches the endpoints its own configuration names (protocol 26, a
//! `capacity` Model's `reach`; PROTOCOL.md). Each distinct endpoint ([`Endpoint`]) gets one
//! bare `HEAD /` through `curl`, as [`crate::gateway`] checks a gateway: all at once, each
//! within [`WITHIN`], with no credential, no header and no `.curlrc` of the person's, through
//! the proxy the harness's own configuration names ([`proxies`]). Any HTTP answer reaches it,
//! whatever its status; a failure says which, naming only the endpoint's scheme, host and
//! port.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use steery_sdk::start::{Command, Stdio};
use steery_sdk::wire::capacity::Reach;

use crate::access::Endpoint;

/// How long one endpoint has to answer: the link and its answer.
pub const WITHIN: Duration = Duration::from_secs(2);
/// How long past [`WITHIN`] `curl` has to end by itself before it is killed.
const GRACE: Duration = Duration::from_secs(1);

/// What `curl` exits with where the TLS handshake or the server's certificate failed. The
/// harness may trust a certificate that `curl` does not (`NODE_EXTRA_CA_CERTS`), so such a
/// failure tells nothing.
const TLS: [i32; 15] = [35, 51, 53, 54, 58, 59, 60, 64, 66, 77, 80, 82, 83, 90, 91];

/// The variables that send requests through a proxy, as harnesses and `curl` read them.
const PROXY: [&str; 8] = [
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

/// The proxy variables of a harness, as `value` reads its own configuration.
pub type Proxies = Vec<(&'static str, String)>;

/// Each proxy variable that `value` gives a value, as the harness's configuration sets it on
/// the harness over this driver's own environment.
pub fn proxies(value: impl Fn(&str) -> Option<String>) -> Proxies {
    PROXY
        .iter()
        .filter_map(|&name| Some((name, value(name).filter(|value| !value.is_empty())?)))
        .collect()
}

/// Whether each of `endpoints` answers, each distinct one probed once, all at once, through
/// `proxies` ([`proxies`]) over this driver's own environment. An endpoint whose probe tells
/// nothing has no entry; with no `curl` here, none has.
pub async fn of(
    endpoints: impl IntoIterator<Item = Endpoint>,
    proxies: &[(&'static str, String)],
) -> BTreeMap<Endpoint, Reach> {
    let Some(curl) = crate::program::on_path("curl") else {
        return BTreeMap::new();
    };
    let mut probes = tokio::task::JoinSet::new();
    for endpoint in endpoints.into_iter().collect::<BTreeSet<_>>() {
        let curl = curl.clone();
        let proxies = proxies.to_vec();
        probes.spawn(async move {
            let reach = probe(&curl, &endpoint, &proxies).await;
            (endpoint, reach)
        });
    }
    let mut reaches = BTreeMap::new();
    while let Some(probed) = probes.join_next().await {
        if let Ok((endpoint, Some(reach))) = probed {
            reaches.insert(endpoint, reach);
        }
    }
    reaches
}

/// Whether the one endpoint `endpoint` answers ([`of`]); none where there is none or the
/// probe tells nothing.
pub async fn at(endpoint: Option<Endpoint>, proxies: &[(&'static str, String)]) -> Option<Reach> {
    let endpoint = endpoint?;
    of([endpoint.clone()], proxies).await.remove(&endpoint)
}

/// `curl`'s `HEAD /` of `endpoint` through `proxies`; none where `curl` did not start, a
/// signal ended it, or TLS failed.
async fn probe(
    curl: &Path,
    endpoint: &Endpoint,
    proxies: &[(&'static str, String)],
) -> Option<Reach> {
    let within = WITHIN.as_secs().to_string();
    let mut command = Command::new(curl);
    command
        // First, so no `.curlrc` of the person adds a header.
        .arg("-q")
        .arg("--globoff")
        .args(["-sS", "-I", "-o", "/dev/null"])
        .args(["--connect-timeout", &within, "--max-time", &within])
        .args(["-w", "%{http_code}"])
        .arg(format!("{endpoint}/"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for (name, value) in proxies {
        command.env(name, value);
    }
    // `curl` reads only the lowercase name for `http`, where a harness also reads the other.
    if let Some((_, value)) = proxies.iter().find(|(name, _)| *name == "HTTP_PROXY")
        && !proxies.iter().any(|(name, _)| *name == "http_proxy")
    {
        command.env("http_proxy", value);
    }
    let unreached = |why: &str| Reach::unreached(format!("{why} at {endpoint}"));
    let timed_out = || unreached(&format!("no answer within {within} s"));
    let output = match tokio::time::timeout(WITHIN + GRACE, command.output_async()).await {
        Ok(Ok(output)) => output,
        Ok(Err(_)) => return None,
        Err(_) => return Some(timed_out()),
    };
    let answered = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u16>()
        .is_ok_and(|status| status != 0);
    Some(match output.status.code()? {
        0 if answered => Reach::Reached,
        6 => unreached("name does not resolve"),
        7 => unreached("connection failed"),
        28 => timed_out(),
        code if TLS.contains(&code) => return None,
        code => unreached(&format!("curl exit {code}")),
    })
}
