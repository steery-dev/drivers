//! Whether a harness reaches the endpoints its own configuration names (protocol 25, a
//! `capacity` Model's `reach`; PROTOCOL.md). Each distinct endpoint ([`Endpoint`]) gets one
//! bare `HEAD /` through `curl`, as [`crate::gateway`] checks a gateway: all at once, each
//! within [`WITHIN`], with no credential, no header and no `.curlrc` of the person's. Any
//! HTTP answer reaches it, whatever its status; a failure says which, naming only the
//! endpoint's scheme, host and port.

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

/// What `curl` exits with where the TLS handshake or the server's certificate failed.
const TLS: [i32; 15] = [35, 51, 53, 54, 58, 59, 60, 64, 66, 77, 80, 82, 83, 90, 91];

/// Whether each of `endpoints` answers, each distinct one probed once, all at once. An
/// endpoint whose probe could not run has no entry; with no `curl` here, none has.
pub async fn of(endpoints: impl IntoIterator<Item = Endpoint>) -> BTreeMap<Endpoint, Reach> {
    let Some(curl) = crate::program::on_path("curl") else {
        return BTreeMap::new();
    };
    let mut probes = tokio::task::JoinSet::new();
    for endpoint in endpoints.into_iter().collect::<BTreeSet<_>>() {
        let curl = curl.clone();
        probes.spawn(async move {
            let reach = probe(&curl, &endpoint).await;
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
/// probe could not run.
pub async fn at(endpoint: Option<Endpoint>) -> Option<Reach> {
    let endpoint = endpoint?;
    of([endpoint.clone()]).await.remove(&endpoint)
}

/// `curl`'s `HEAD /` of `endpoint`; none where `curl` did not start or a signal ended it.
async fn probe(curl: &Path, endpoint: &Endpoint) -> Option<Reach> {
    let within = WITHIN.as_secs().to_string();
    let mut command = Command::new(curl);
    command
        // First, so no `.curlrc` of the person adds a header.
        .arg("-q")
        .args(["-sS", "-I", "-o", "/dev/null"])
        .args(["--connect-timeout", &within, "--max-time", &within])
        .args(["-w", "%{http_code}"])
        .arg(format!("{endpoint}/"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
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
        7 => unreached("connection refused"),
        28 => timed_out(),
        code if TLS.contains(&code) => unreached("TLS failed"),
        code => unreached(&format!("curl exit {code}")),
    })
}
