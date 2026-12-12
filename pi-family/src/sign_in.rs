//! The one need the harness has (PROTOCOL.md §4.1, Needs): a model provider signed in, where
//! it lists no model. Its person gives it in one of these ways:
//!
//! - An Anthropic API key, which the runtime keeps and sets as `ANTHROPIC_API_KEY` on every
//!   host.
//! - In omp, omp's own `omp login <provider>`, run unmodified on a terminal of the driver's
//!   ([`steery_driver_common::login`]); omp keeps what that gives, the driver nothing. pi has
//!   no login command (its `/login` is typed inside it): it has the key alone.
//! - In omp, a company's Claude gateway: [`claude::gateway_way`], the way canvas and Claude
//!   Code offer in the same shape, so the runtime asks all of them on one card. The key is
//!   tried once before the `done`. omp gets the gateway as a provider of its own
//!   ([`crate::omp_gateway`]), never as `ANTHROPIC_BASE_URL`: omp sends a stored Anthropic
//!   login (OAuth `sk-ant-oat`) in place of `ANTHROPIC_API_KEY`, so that variable would send
//!   the plan token to the gateway, and omp signs the login out when the gateway refuses it.
//!   omp has no command that says, without the secret, whether a login is stored.
//!
//! pi has no gateway way: it reads a gateway from its own `models.json`, and nothing has tried
//! the provider there.
//!
//! A key or a gateway replaces the other, so from protocol 15 each `done` unsets the variables
//! of the way it replaces. A provider sign-in unsets none: omp keeps it beside them.
//!
//! omp's and pi's own Claude sign-in is none of its ways: it signs a third-party app in to a
//! Claude plan, which Anthropic's terms forbid.

use steery_driver_common::login::{self, Login, Waiting};
use steery_driver_common::program::terminal_helper;
use steery_driver_common::{anthropic, claude, gateway};
use steery_sdk::wire::harness::{Field, Give, Given, Need, NeedLink, Way};
use steery_sdk::Error;

use crate::{Harness, omp_gateway};

/// The need, by its id in every plan.
pub const NEED: &str = "sign-in";
/// The field a return fills, or its person pastes into.
const ADDRESS: &str = "address";

/// How long `omp login` has to print its link: within 3 s each (18.12.6), a device code's
/// request to its vendor among them.
const LINK_WITHIN: std::time::Duration = std::time::Duration::from_secs(15);

/// How an omp provider's sign-in comes back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Returns {
    /// The browser returns to an address: a loopback one omp listens on, or one of an app
    /// (`vscode://`, `zcode://`) whose address its person pastes; omp reads an address or
    /// a code on its prompt.
    Address,
    /// omp asks the vendor until its person signed in on its page, typing the code omp
    /// shows, where it shows one.
    Code,
}

/// An OAuth provider `omp login` signs in to, by its id there.
struct Provider {
    id: &'static str,
    label: &'static str,
    returns: Returns,
    /// A question omp asks before its link, answered with Enter (its default).
    asks_first: Option<&'static str>,
}

/// omp's OAuth providers but Anthropic's, as omp 18.12.6 signs in to each. omp lists its
/// providers' ids and names (RPC `get_login_providers`, the `omp login` picker) but not how
/// each signs in: most of them only read an API key on omp's prompt. So the list is the
/// driver's. Left out: `perplexity` and `snowflake`, which ask an email or an account
/// first. `github-copilot` asks a GitHub Enterprise domain first, answered with Enter:
/// github.com.
const PROVIDERS: [Provider; 17] = [
    address("openai-codex", "ChatGPT Plus/Pro (Codex)"),
    address("google-gemini-cli", "Google Cloud Code Assist (Gemini CLI)"),
    address("google-antigravity", "Google Antigravity"),
    address("openrouter", "OpenRouter"),
    address("devin", "Devin"),
    address("stencil", "Stencil"),
    address("gitlab-duo", "GitLab Duo"),
    address("gitlab-duo-agent", "GitLab Duo Agent"),
    address("zai-coding-plan", "Z.AI GLM Coding Plan"),
    code("openai-codex-device", "ChatGPT Plus/Pro (Codex) by a code"),
    Provider {
        id: "github-copilot",
        label: "GitHub Copilot",
        returns: Returns::Code,
        asks_first: Some("GitHub Enterprise"),
    },
    code("cursor", "Cursor"),
    code("kimi-code", "Kimi Code"),
    code("xai-oauth", "xAI Grok (SuperGrok or X Premium+)"),
    code("muse-code", "Muse Code"),
    code("factory-droid", "Factory Droid"),
    code("kilo", "Kilo Gateway"),
];

const fn address(id: &'static str, label: &'static str) -> Provider {
    Provider {
        id,
        label,
        returns: Returns::Address,
        asks_first: None,
    }
}

const fn code(id: &'static str, label: &'static str) -> Provider {
    Provider {
        id,
        label,
        returns: Returns::Code,
        asks_first: None,
    }
}

impl Provider {
    /// The step its started sign-in asks next.
    fn step(&self) -> String {
        match self.returns {
            Returns::Address => format!("{}-return", self.id),
            Returns::Code => format!("{}-code", self.id),
        }
    }
}

/// The need, where the harness is found here and lists no model: in omp a way per OAuth
/// provider, those whose return the Steery app catches first, then the key.
pub fn need(harness: Harness) -> Need {
    let label = harness.label();
    let key = anthropic::way(format!(
        "Your Claude Console account pays for each token, on every host. {label} then runs \
         Claude models through Anthropic's API."
    ));
    match harness {
        Harness::Pi => Need {
            id: NEED.into(),
            title: format!("Give {label} an Anthropic API key?"),
            line: format!(
                "{label} has no model provider signed in on this host. It cannot run a turn here."
            ),
            ways: vec![key],
        },
        Harness::Omp => Need {
            id: NEED.into(),
            title: format!("Sign {label} in to a model provider?"),
            line: format!(
                "{label} has no model provider signed in on this host. It cannot run a turn here."
            ),
            ways: PROVIDERS
                .iter()
                .map(|provider| Way {
                    id: provider.id.into(),
                    label: format!("Sign in with {}", provider.label),
                    about: Some(
                        "omp's own sign-in. This host keeps it. Each new host asks again.".into(),
                    ),
                    link: None,
                    fields: Vec::new(),
                    ends_at: None,
                })
                .chain([
                    key,
                    claude::gateway_way(
                        "For a company that sends Claude through its own gateway. Every host \
                         uses this address and key. omp then runs the gateway's models."
                            .into(),
                    ),
                ])
                .collect(),
        },
    }
}

/// The need that a person asked to give again, where the harness lists a model already: the
/// same ways, in a question about a change.
pub fn change(harness: Harness) -> Need {
    let label = harness.label();
    Need {
        title: match harness {
            Harness::Pi => format!("Change how {label} gets its Anthropic API key?"),
            Harness::Omp => format!("Change how {label} signs in to a model provider?"),
        },
        line: format!(
            "{label} has a model provider signed in on this host. Pick a new way to sign in."
        ),
        ..need(harness)
    }
}

/// The sign-in need of the plan, where the harness is found: the one that lacks where
/// `lacks`; else, where the person `ask`ed to give it again, the sign-in as a change.
pub fn sign_in_need(harness: Harness, lacks: bool, ask: bool) -> Option<Need> {
    match (lacks, ask) {
        (true, _) => Some(need(harness)),
        (false, true) => Some(change(harness)),
        (false, false) => None,
    }
}

/// The `done` of a provider's sign-in. omp keeps what that gives itself: no variable is
/// given or unset.
fn signed_in(label: &str) -> Given {
    Given::Done {
        line: format!("{label} is signed in on this host"),
        env: Default::default(),
        unset: Vec::new(),
    }
}

/// The sign-in started here and waiting for its person.
#[derive(Default, Clone)]
pub struct SignIns(Waiting);

impl SignIns {
    /// `needs/give`. `unsets` is whether the driver picked protocol 15 or newer.
    pub async fn give(&self, harness: Harness, give: Give, unsets: bool) -> Result<Given, Error> {
        let label = harness.label();
        if give.need != NEED {
            return Err(no_way(format!("{label} has no need {} here", give.need)));
        }
        if give.way == anthropic::WAY {
            self.0.end();
            let line = format!("{label} runs Claude with your Anthropic API key");
            // omp's gateway is its own provider, which the key does not outrank: the person
            // changed how omp signs in, so the gateway goes.
            let outranked: &[&str] = match (harness, unsets) {
                (Harness::Omp, true) => &omp_gateway::VARIABLES,
                _ => &[],
            };
            return anthropic::give(&give.values, &line, outranked);
        }
        if give.way == gateway::WAY && harness == Harness::Omp {
            self.0.end();
            let accepted = claude::gateway_accepted(&give.values, label).await?;
            return Ok(Given::Done {
                line: accepted.line.clone(),
                env: omp_gateway::env(&accepted),
                // The key that the gateway replaces, which would list Anthropic's models
                // beside the gateway's.
                unset: match unsets {
                    true => vec![anthropic::VARIABLE.to_owned()],
                    false => Vec::new(),
                },
            });
        }
        if harness == Harness::Omp {
            if let Some(provider) = PROVIDERS.iter().find(|provider| provider.id == give.way) {
                return self.start(provider).await;
            }
            if self.0.waits_on(&give.way) {
                let given = give.values.get(ADDRESS).map_or("", String::as_str);
                self.0.give(&give.way, given, label).await?;
                return Ok(signed_in(label));
            }
        }
        Err(no_way(format!(
            "{label} has no need {} with the way {} here",
            give.need, give.way
        )))
    }

    /// Start `omp login <provider>` and answer the step its link is. A sign-in started
    /// before is ended.
    async fn start(&self, provider: &Provider) -> Result<Given, Error> {
        self.0.end();
        let binary = Harness::Omp
            .binary()
            .ok_or_else(|| Error::refused(steery_sdk::refusal::Word::NoBinary, "omp is not installed here"))?;
        let mut command = terminal_helper(&binary);
        command.args(["login", provider.id]);
        let address = provider.returns == Returns::Address;
        let mut running = Login::start(command, provider.step(), address)
            .map_err(|e| refused(format!("omp login did not start: {e}")))?;
        if let Some(question) = provider.asks_first {
            running
                .shows(LINK_WITHIN, |shown| shown.contains(question).then_some(()))
                .await
                .ok_or_else(|| unprinted(&running))?;
            running
                .type_line("")
                .map_err(|e| refused(format!("omp login did not take the answer: {e}")))?;
        }
        // omp prints its link on the line after this one, then what to do with it, and
        // then that it waits (GitHub Copilot's code is its last line).
        let printed = running
            .shows(LINK_WITHIN, |shown| {
                let rest = &shown[shown.find("Open this URL in your browser:")?..];
                let url = login::link(rest)?;
                let code = login::after(rest, "Enter code:");
                (code.is_some() || rest.contains("Waiting for")).then_some((url, code))
            })
            .await;
        let (url, code) = printed.ok_or_else(|| unprinted(&running))?;
        let returns = running.link(&url);
        let ends_at = self.0.keep(running);
        let name = provider.label;
        Ok(Given::Next(match provider.returns {
            Returns::Address => Way {
                id: provider.step(),
                label: format!("Sign in to {name}"),
                about: Some(
                    "Sign in on its page. If the page ends on an address that does not load, \
                     paste that address here. If the page shows a code, paste the code here."
                        .into(),
                ),
                link: Some(NeedLink {
                    label: format!("Sign in to {name}"),
                    url,
                    fills: returns.then(|| ADDRESS.into()),
                }),
                fields: vec![Field {
                    name: ADDRESS.into(),
                    label: "Address or code".into(),
                    about: Some(
                        "The address where your browser ended, or the code that its page shows. \
                         Leave it empty when you are signed in."
                            .into(),
                    ),
                    secret: true,
                }],
                ends_at: Some(ends_at),
            },
            Returns::Code => Way {
                id: provider.step(),
                label: match &code {
                    Some(code) => format!("Enter code {code} for {name}"),
                    None => format!("Sign in to {name}"),
                },
                about: Some(match &code {
                    Some(code) => {
                        format!("Open the page, sign in, and enter {code}. Then continue.")
                    }
                    None => "Open the page and sign in. Then continue.".into(),
                }),
                link: Some(NeedLink {
                    label: "Open the sign-in page".into(),
                    url,
                    fills: None,
                }),
                fields: Vec::new(),
                ends_at: Some(ends_at),
            },
        }))
    }
}

/// Why a started login gave no link: its own last line, where it printed one.
fn unprinted(running: &Login) -> Error {
    steery_driver_common::outcome::failed(running.last_line().unwrap_or_else(|| {
        format!(
            "omp login printed no sign-in link within {} s",
            LINK_WITHIN.as_secs()
        )
    }))
}

/// A need or way that the harness does not offer here: the person picked what it cannot do.
fn no_way(line: impl Into<String>) -> Error {
    Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, line)
}

fn refused(line: impl Into<String>) -> Error {
    steery_driver_common::outcome::unclassified(line)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// The ways of a harness's need, by id.
    fn ids(harness: Harness) -> Vec<String> {
        need(harness).ways.into_iter().map(|way| way.id).collect()
    }

    /// The runtime merges ways of one shape across harnesses into one card: omp's gateway is
    /// the way that canvas and Claude Code ask, with only its `about` its own. pi has none.
    #[test]
    fn omp_offers_the_gateway_in_the_shape_of_canvas_and_claude_code() {
        let shared = claude::gateway_way(String::new());
        let way = need(Harness::Omp).ways.pop().expect("a way");
        assert!(way.about.as_deref().is_some_and(|about| !about.is_empty()));
        assert_eq!(
            Way { about: None, ..way },
            Way {
                about: None,
                ..shared
            }
        );
        assert_eq!(ids(Harness::Pi), [anthropic::WAY]);
    }

    const KEY: &[(&str, &str)] = &[("key", "sk-ant-api03-abc")];
    const SECRET: &str = "gw-secret-key-0123456789";

    fn give_of(way: &str, pairs: &[(&str, &str)]) -> Give {
        Give {
            need: NEED.into(),
            way: way.into(),
            values: values(pairs),
        }
    }

    /// A gateway on this computer that answers its first request with `reply`, and hands the
    /// head of that request to the test.
    fn serving(reply: &'static str) -> (String, std::sync::mpsc::Receiver<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = stream.read(&mut buf).unwrap();
                if read == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..read]);
            }
            tx.send(String::from_utf8_lossy(&head).into_owned())
                .unwrap();
            stream.write_all(reply.as_bytes()).unwrap();
        });
        (address, rx)
    }

    const TAKEN: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{\"data\":[]}";

    /// omp gets the gateway as variables of the driver's own, never as Anthropic's: the key
    /// is tried once in the header the person chose, and the key of the other way goes
    /// (from protocol 15).
    #[tokio::test]
    async fn the_gateway_gives_omp_its_own_variables_and_unsets_the_api_key() {
        for (header, expected) in [("", "authorization: bearer "), ("x-api-key", "x-api-key: ")] {
            let (address, seen) = serving(TAKEN);
            let give = give_of(
                gateway::WAY,
                &[("url", &address), ("key", SECRET), ("header", header)],
            );
            let given = SignIns::default()
                .give(Harness::Omp, give, true)
                .await
                .unwrap();
            let Given::Done { line, env, unset } = given else {
                panic!("a next step");
            };
            assert_eq!(line, format!("omp uses your company's gateway at {address}"));
            assert_eq!(
                env,
                BTreeMap::from([
                    (omp_gateway::URL.to_owned(), address.clone()),
                    (omp_gateway::KEY.to_owned(), SECRET.to_owned()),
                    (
                        omp_gateway::HEADER.to_owned(),
                        if header.is_empty() { "bearer" } else { header }.to_owned()
                    ),
                ])
            );
            assert_eq!(unset, [anthropic::VARIABLE]);
            let head = seen.recv().unwrap().to_ascii_lowercase();
            assert!(head.starts_with("get /v1/models http/1.1"), "{head}");
            assert!(head.contains(&format!("{expected}{SECRET}")), "{head}");
            // Protocol 14 and older name no `unset`.
            let (address, _seen) = serving(TAKEN);
            let give = give_of(gateway::WAY, &[("url", &address), ("key", SECRET)]);
            let given = SignIns::default()
                .give(Harness::Omp, give, false)
                .await
                .unwrap();
            assert!(matches!(given, Given::Done { unset, .. } if unset.is_empty()));
        }
    }

    /// A gateway that refuses the key gives nothing, and says its own words. pi has no such
    /// way.
    #[tokio::test]
    async fn a_refused_gateway_key_gives_nothing_and_pi_has_no_gateway_way() {
        let (address, _seen) = serving(
            "HTTP/1.1 401 Unauthorized\r\nconnection: close\r\n\r\n{\"error\":\"Invalid API key\"}",
        );
        let give = give_of(gateway::WAY, &[("url", &address), ("key", SECRET)]);
        let Err(Error::Refused(outcome)) = SignIns::default()
            .give(Harness::Omp, give.clone(), true)
            .await
        else {
            panic!("a refused key was given");
        };
        assert_eq!(outcome.word, steery_sdk::refusal::Word::Unclassified);
        let line = outcome.evidence.line;
        assert!(line.contains("refused your key (HTTP 401): Invalid API key."), "{line}");
        assert!(!line.contains(SECRET), "{line}");
        let Err(Error::Refused(outcome)) = SignIns::default().give(Harness::Pi, give, true).await
        else {
            panic!("pi took a gateway");
        };
        assert_eq!(outcome.word, steery_sdk::refusal::Word::SelectionUnsupported);
    }

    /// The API key sets its variable. In omp, from protocol 15, it unsets the gateway it
    /// replaces: no variable of it stays for a provider that is no longer asked for.
    #[tokio::test]
    async fn the_api_key_sets_its_variable_and_unsets_the_gateway_in_omp() {
        for (harness, unsets, unset) in [
            (Harness::Omp, true, omp_gateway::VARIABLES.to_vec()),
            (Harness::Omp, false, Vec::new()),
            (Harness::Pi, true, Vec::new()),
        ] {
            let given = SignIns::default()
                .give(harness, give_of(anthropic::WAY, KEY), unsets)
                .await
                .unwrap();
            let Given::Done {
                env, unset: gone, ..
            } = given
            else {
                panic!("a next step");
            };
            assert_eq!(env[anthropic::VARIABLE], "sk-ant-api03-abc");
            assert_eq!(gone, unset, "{} {unsets}", harness.label());
        }
    }

    /// A provider's sign-in is kept by omp itself: no variable is unset.
    #[test]
    fn a_provider_sign_in_unsets_nothing() {
        let given = signed_in("omp");
        assert!(
            matches!(given, Given::Done { env, unset, .. } if env.is_empty() && unset.is_empty())
        );
    }

    /// A harness that lists a model plans the sign-in only where the person asked, as a
    /// change; one that lists none plans the need that lacks, asked or not.
    #[test]
    fn the_plan_has_the_sign_in_as_a_change_only_where_asked() {
        for harness in [Harness::Omp, Harness::Pi] {
            let asked = sign_in_need(harness, false, true).expect("asked");
            assert_eq!(asked.id, NEED);
            assert_eq!(asked.title, change(harness).title);
            assert!(sign_in_need(harness, false, false).is_none());
            for ask in [false, true] {
                let lacking = sign_in_need(harness, true, ask).expect("lacks");
                assert_eq!(lacking.title, need(harness).title);
            }
        }
    }

    /// Protocol 14 ignores `ask`; protocol 15 reads it.
    #[test]
    fn only_protocol_15_reads_the_ask() {
        let ask = [NEED.to_owned()];
        let asks = steery_driver_common::program::asks;
        assert!(asks(15, &ask, NEED));
        assert!(!asks(14, &ask, NEED));
        assert!(!asks(15, &[], NEED));
    }

    #[test]
    fn a_change_keeps_the_ways_and_says_what_is_there() {
        for harness in [Harness::Omp, Harness::Pi] {
            let (lacking, change) = (need(harness), change(harness));
            assert_eq!(change.id, lacking.id);
            assert_eq!(change.ways, lacking.ways);
            assert_eq!(
                change.line,
                format!(
                    "{} has a model provider signed in on this host. Pick a new way to sign in.",
                    harness.label()
                )
            );
            assert_ne!(change.title, lacking.title);
        }
    }
}
