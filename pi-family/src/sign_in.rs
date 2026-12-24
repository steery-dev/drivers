//! The one need the harness has (PROTOCOL.md §4.1, Needs): a model provider signed in, where
//! it lists no model. Its person gives it in one of these ways:
//!
//! - An Anthropic API key, which the runtime keeps and sets as `ANTHROPIC_API_KEY` on every
//!   host.
//! - The harness's own CLI sign-in, run unmodified on a terminal of the driver's
//!   ([`steery_driver_common::login`]): `omp login <provider>` in omp, and
//!   `pi auth login <provider>` in pi (pi 1.5.1+). The harness keeps what that gives, the
//!   driver nothing.
//! - A company's Claude gateway: [`claude::gateway_way`], the way canvas and Claude Code
//!   offer in the same shape, so the runtime asks all of them on one card. The key is tried
//!   once before the `done`. Each harness gets the gateway as a provider of its own
//!   ([`crate::omp_gateway`] in `models.yml`, [`crate::pi_gateway`] in `models.json`), never
//!   as `ANTHROPIC_BASE_URL`, so a stored Anthropic login is never sent to the gateway.
//!
//! A key or a gateway replaces the other, so from protocol 15 each `done` unsets the variables
//! of the way it replaces. A provider sign-in unsets none: the harness keeps it beside them.
//!
//! omp's and pi's own Claude sign-in is none of its ways: it signs a third-party app in to a
//! Claude plan, which Anthropic's terms forbid.

use steery_driver_common::login::{self, Login, Waiting};
use steery_driver_common::program::terminal_helper;
use steery_driver_common::{anthropic, claude, gateway};
use steery_sdk::Error;
use steery_sdk::wire::harness::{Field, Give, Given, Need, NeedLink, Way};

use crate::{Harness, omp_gateway, pi_gateway};

/// The need, by its id in every plan.
pub const NEED: &str = "sign-in";
/// The field a return fills, or its person pastes into.
const ADDRESS: &str = "address";

/// How long `omp login` / `pi auth login` has to print its link: within 3 s each, a device
/// code's request to its vendor among them.
const LINK_WITHIN: std::time::Duration = std::time::Duration::from_secs(15);

/// How a provider's sign-in comes back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Returns {
    /// The browser returns to an address: a loopback one the harness listens on, or one of an
    /// app (`vscode://`, `zcode://`) whose address its person pastes; the harness reads an
    /// address or a code on its prompt.
    Address,
    /// The harness asks the vendor until its person signed in on its page, typing the code it
    /// shows, where it shows one.
    Code,
}

/// An OAuth provider `omp login` or `pi auth login` signs in to.
struct Provider {
    /// Way id in Steery's sign-in need.
    id: &'static str,
    /// Provider argument passed to the CLI (`omp login <cli>` or `pi auth login <cli>`).
    cli: &'static str,
    label: &'static str,
    returns: Returns,
    /// Pass `--no-browser` to `pi auth login` (skips launching a local browser, and selects
    /// device-code sign-in where a provider offers both browser and device-code).
    no_browser: bool,
    /// A question the harness asks before its link, answered with Enter (its default).
    asks_first: Option<&'static str>,
}

/// omp's OAuth providers but Anthropic's, as omp 18.12.6 signs in to each.
const OMP_PROVIDERS: [Provider; 17] = [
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
        cli: "github-copilot",
        label: "GitHub Copilot",
        returns: Returns::Code,
        no_browser: false,
        asks_first: Some("GitHub Enterprise"),
    },
    code("cursor", "Cursor"),
    code("kimi-code", "Kimi Code"),
    code("xai-oauth", "xAI Grok (SuperGrok or X Premium+)"),
    code("muse-code", "Muse Code"),
    code("factory-droid", "Factory Droid"),
    code("kilo", "Kilo Gateway"),
];

/// pi's account OAuth providers (`pi auth login <provider>`, pi 1.5.1+), excluding Anthropic.
const PI_PROVIDERS: [Provider; 9] = [
    Provider {
        id: "openai-codex",
        cli: "openai-codex",
        label: "ChatGPT Plus/Pro (Codex)",
        returns: Returns::Address,
        no_browser: false,
        asks_first: None,
    },
    Provider {
        id: "openai",
        cli: "openai",
        label: "ChatGPT plan (OpenAI API)",
        returns: Returns::Address,
        no_browser: true,
        asks_first: None,
    },
    Provider {
        id: "google-ai-ultra",
        cli: "google-ai-ultra",
        label: "Google AI Ultra plan",
        returns: Returns::Address,
        no_browser: true,
        asks_first: None,
    },
    Provider {
        id: "openrouter",
        cli: "openrouter",
        label: "OpenRouter",
        returns: Returns::Address,
        no_browser: true,
        asks_first: None,
    },
    Provider {
        id: "openai-codex-device",
        cli: "openai-codex",
        label: "ChatGPT Plus/Pro (Codex) by a code",
        returns: Returns::Code,
        no_browser: true,
        asks_first: None,
    },
    Provider {
        id: "github-copilot",
        cli: "github-copilot",
        label: "GitHub Copilot",
        returns: Returns::Code,
        no_browser: true,
        asks_first: Some("GitHub Enterprise"),
    },
    Provider {
        id: "kimi-coding",
        cli: "kimi-coding",
        label: "Kimi Code",
        returns: Returns::Code,
        no_browser: true,
        asks_first: None,
    },
    Provider {
        id: "meta",
        cli: "meta",
        label: "Meta Muse",
        returns: Returns::Code,
        no_browser: true,
        asks_first: None,
    },
    Provider {
        id: "xai",
        cli: "xai",
        label: "xAI Grok (SuperGrok or X Premium)",
        returns: Returns::Code,
        no_browser: true,
        asks_first: None,
    },
];

fn providers(harness: Harness) -> &'static [Provider] {
    match harness {
        Harness::Omp => &OMP_PROVIDERS,
        Harness::Pi => &PI_PROVIDERS,
    }
}

const fn address(id: &'static str, label: &'static str) -> Provider {
    Provider {
        id,
        cli: id,
        label,
        returns: Returns::Address,
        no_browser: false,
        asks_first: None,
    }
}

const fn code(id: &'static str, label: &'static str) -> Provider {
    Provider {
        id,
        cli: id,
        label,
        returns: Returns::Code,
        no_browser: false,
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

/// The need, where the harness is found here and lists no model: a way per OAuth provider,
/// those whose return the Steery app catches first, then the Anthropic API key, then a
/// company's Claude gateway.
pub fn need(harness: Harness) -> Need {
    let label = harness.label();
    let key = anthropic::way(format!(
        "Your Claude Console account pays for each token, on every host. {label} then runs \
         Claude models through Anthropic's API."
    ));
    let gateway = claude::gateway_way(format!(
        "For a company that sends Claude through its own gateway. Every host uses this address \
         and key. {label} then runs the gateway's models."
    ));
    Need {
        id: NEED.into(),
        title: format!("Sign {label} in to a model provider?"),
        line: format!(
            "{label} has no model provider signed in on this host. It cannot run a turn here."
        ),
        ways: providers(harness)
            .iter()
            .map(|provider| Way {
                id: provider.id.into(),
                label: format!("Sign in with {}", provider.label),
                about: Some(format!(
                    "{label}'s own sign-in. This host keeps it. Each new host asks again."
                )),
                link: None,
                fields: Vec::new(),
                ends_at: None,
            })
            .chain([key, gateway])
            .collect(),
    }
}

/// The need that a person asked to give again, where the harness lists a model already: the
/// same ways, in a question about a change.
pub fn change(harness: Harness) -> Need {
    let label = harness.label();
    Need {
        title: format!("Change how {label} signs in to a model provider?"),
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

/// The `done` of a provider's sign-in. The harness keeps what that gives itself: no variable
/// is given or unset.
fn signed_in(label: &str) -> Given {
    Given::Done {
        line: format!("{label} is signed in on this host"),
        env: Default::default(),
        unset: Vec::new(),
    }
}

/// Extract the sign-in `(url, optional_device_code)` from the CLI's terminal output once the
/// full link (and any device code) has been printed.
fn parse_login_output(
    harness: Harness,
    returns: Returns,
    shown: &str,
) -> Option<(String, Option<String>)> {
    match harness {
        Harness::Omp => {
            let rest = &shown[shown.find("Open this URL in your browser:")?..];
            let url = login::link(rest)?;
            let code = login::after(rest, "Enter code:");
            (code.is_some() || rest.contains("Waiting for")).then_some((url, code))
        }
        Harness::Pi => match returns {
            Returns::Address => {
                let rest = &shown[shown.find("Open this URL to sign in:")?..];
                let url = login::link(rest)?;
                let at = rest.find(&url)?;
                let after = &rest[at + url.len()..];
                (after.starts_with('\n') || after.starts_with('\r') || after.starts_with(' '))
                    .then_some((url, None))
            }
            Returns::Code => {
                let rest = &shown[shown.find("Open ")?..];
                let url = login::link(rest)?;
                let code = login::after(rest, "enter code:")?;
                rest.contains("Waiting for authentication")
                    .then_some((url, Some(code)))
            }
        },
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
            // The gateway is its own provider, which the key does not outrank: the person
            // changed how the harness signs in, so the gateway goes.
            let outranked: &[&str] = match (harness, unsets) {
                (Harness::Omp, true) => &omp_gateway::VARIABLES,
                (Harness::Pi, true) => &pi_gateway::VARIABLES,
                (_, false) => &[],
            };
            return anthropic::give(&give.values, &line, outranked);
        }
        if give.way == gateway::WAY {
            self.0.end();
            let accepted = claude::gateway_accepted(&give.values, label).await?;
            let env = match harness {
                Harness::Omp => omp_gateway::env(&accepted),
                Harness::Pi => pi_gateway::env(&accepted),
            };
            return Ok(Given::Done {
                line: accepted.line,
                env,
                // The key that the gateway replaces, which would list Anthropic's models
                // beside the gateway's.
                unset: match unsets {
                    true => vec![anthropic::VARIABLE.to_owned()],
                    false => Vec::new(),
                },
            });
        }
        if let Some(provider) = providers(harness)
            .iter()
            .find(|provider| provider.id == give.way)
        {
            return self.start(harness, provider).await;
        }
        if self.0.waits_on(&give.way) {
            let given = give.values.get(ADDRESS).map_or("", String::as_str);
            self.0.give(&give.way, given, label).await?;
            return Ok(signed_in(label));
        }
        Err(no_way(format!(
            "{label} has no need {} with the way {} here",
            give.need, give.way
        )))
    }

    /// Start `omp login <provider>` or `pi auth login <provider>` and answer the step its
    /// link is. A sign-in started before is ended.
    async fn start(&self, harness: Harness, provider: &Provider) -> Result<Given, Error> {
        self.0.end();
        let label = harness.label();
        let binary = harness.binary().ok_or_else(|| {
            Error::refused(
                steery_sdk::refusal::Word::NoBinary,
                format!("{label} is not installed here"),
            )
        })?;
        let mut command = terminal_helper(&binary);
        let cmd_name = match harness {
            Harness::Omp => {
                command.args(["login", provider.cli]);
                "omp login"
            }
            Harness::Pi => {
                command.args(["auth", "login", provider.cli]);
                if provider.no_browser {
                    command.arg("--no-browser");
                }
                "pi auth login"
            }
        };
        let address = provider.returns == Returns::Address;
        let mut running = Login::start(command, provider.step(), address)
            .map_err(|e| refused(format!("{cmd_name} did not start: {e}")))?;
        if let Some(question) = provider.asks_first {
            running
                .shows(LINK_WITHIN, |shown| shown.contains(question).then_some(()))
                .await
                .ok_or_else(|| unprinted(cmd_name, &running))?;
            running
                .type_line("")
                .map_err(|e| refused(format!("{cmd_name} did not take the answer: {e}")))?;
        }
        let printed = running
            .shows(LINK_WITHIN, |shown| {
                parse_login_output(harness, provider.returns, shown)
            })
            .await;
        let (url, code) = printed.ok_or_else(|| unprinted(cmd_name, &running))?;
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
fn unprinted(cmd_name: &str, running: &Login) -> Error {
    steery_driver_common::outcome::failed(running.last_line().unwrap_or_else(|| {
        format!(
            "{cmd_name} printed no sign-in link within {} s",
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

    /// The runtime merges ways of one shape across harnesses into one card: both omp's and
    /// pi's gateway match the way that canvas and Claude Code ask, with only `about` their own.
    #[test]
    fn both_harnesses_offer_the_gateway_in_the_shape_of_canvas_and_claude_code() {
        let shared = claude::gateway_way(String::new());
        for harness in [Harness::Omp, Harness::Pi] {
            let way = need(harness).ways.pop().expect("a way");
            assert!(way.about.as_deref().is_some_and(|about| !about.is_empty()));
            assert_eq!(
                Way { about: None, ..way },
                Way {
                    about: None,
                    ..shared.clone()
                }
            );
        }
        let pi_ids: Vec<String> = need(Harness::Pi).ways.into_iter().map(|w| w.id).collect();
        assert!(pi_ids.iter().any(|id| id == "openai-codex"));
        assert!(pi_ids.iter().any(|id| id == "google-ai-ultra"));
        assert!(pi_ids.iter().any(|id| id == "github-copilot"));
        assert!(pi_ids.iter().any(|id| id == anthropic::WAY));
        assert!(pi_ids.iter().any(|id| id == gateway::WAY));
    }

    #[test]
    fn pi_auth_login_output_parsers_extract_url_and_device_code() {
        let auth = "Open this URL to sign in:\n  https://auth.openai.com/oauth/authorize?state=abc\nComplete login in your browser:\n";
        assert_eq!(
            parse_login_output(Harness::Pi, Returns::Address, auth),
            Some((
                "https://auth.openai.com/oauth/authorize?state=abc".into(),
                None
            ))
        );
        // Incomplete line (no trailing newline yet) waits for full URL.
        assert_eq!(
            parse_login_output(
                Harness::Pi,
                Returns::Address,
                "Open this URL to sign in:\n  https://auth.openai.com/part"
            ),
            None
        );
        let device = "Open https://github.com/login/device and enter code: ABCD-1234\nWaiting for authentication...\n";
        assert_eq!(
            parse_login_output(Harness::Pi, Returns::Code, device),
            Some((
                "https://github.com/login/device".into(),
                Some("ABCD-1234".into())
            ))
        );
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

    /// Both omp and pi get the gateway as variables of their own, never as Anthropic's: the
    /// key is tried once in the header the person chose, and the key of the other way goes
    /// (from protocol 15).
    #[tokio::test]
    async fn the_gateway_gives_each_harness_its_own_variables_and_unsets_the_api_key() {
        for (harness, url_var, key_var, header_var) in [
            (
                Harness::Omp,
                omp_gateway::URL,
                omp_gateway::KEY,
                omp_gateway::HEADER,
            ),
            (
                Harness::Pi,
                pi_gateway::URL,
                pi_gateway::KEY,
                pi_gateway::HEADER,
            ),
        ] {
            for (header, expected) in [("", "authorization: bearer "), ("x-api-key", "x-api-key: ")]
            {
                let (address, seen) = serving(TAKEN);
                let give = give_of(
                    gateway::WAY,
                    &[("url", &address), ("key", SECRET), ("header", header)],
                );
                let given = SignIns::default().give(harness, give, true).await.unwrap();
                let Given::Done { line, env, unset } = given else {
                    panic!("a next step");
                };
                assert_eq!(
                    line,
                    format!(
                        "{} uses your company's gateway at {address}",
                        harness.label()
                    )
                );
                assert_eq!(
                    env,
                    BTreeMap::from([
                        (url_var.to_owned(), address.clone()),
                        (key_var.to_owned(), SECRET.to_owned()),
                        (
                            header_var.to_owned(),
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
                let given = SignIns::default().give(harness, give, false).await.unwrap();
                assert!(matches!(given, Given::Done { unset, .. } if unset.is_empty()));
            }
        }
    }

    /// A gateway that refuses the key gives nothing, and says its own words, in both harnesses.
    #[tokio::test]
    async fn a_refused_gateway_key_gives_nothing() {
        for harness in [Harness::Omp, Harness::Pi] {
            let (address, _seen) = serving(
                "HTTP/1.1 401 Unauthorized\r\nconnection: close\r\n\r\n{\"error\":\"Invalid API key\"}",
            );
            let give = give_of(gateway::WAY, &[("url", &address), ("key", SECRET)]);
            let Err(Error::Refused(outcome)) = SignIns::default().give(harness, give, true).await
            else {
                panic!("a refused key was given");
            };
            assert_eq!(outcome.word, steery_sdk::refusal::Word::Unclassified);
            let line = outcome.evidence.line;
            assert!(
                line.contains("refused your key (HTTP 401): Invalid API key."),
                "{line}"
            );
            assert!(!line.contains(SECRET), "{line}");
        }
    }

    /// The API key sets its variable, and from protocol 15 unsets the gateway it replaces.
    #[tokio::test]
    async fn the_api_key_sets_its_variable_and_unsets_the_gateway() {
        for (harness, unsets, unset) in [
            (Harness::Omp, true, omp_gateway::VARIABLES.to_vec()),
            (Harness::Omp, false, Vec::new()),
            (Harness::Pi, true, pi_gateway::VARIABLES.to_vec()),
            (Harness::Pi, false, Vec::new()),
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

    /// A provider's sign-in is kept by the harness itself: no variable is unset.
    #[test]
    fn a_provider_sign_in_unsets_nothing() {
        let given = signed_in("pi");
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
