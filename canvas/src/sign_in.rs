//! The one need the canvas has (PROTOCOL.md §4.1, Needs): a sign-in to Claude or Gemini,
//! where the check of [`crate::access`] says the plotter's model does not answer. The canvas
//! reads Claude Code's own variables, so its person gives it in one of Claude Code's three
//! ways ([`steery_driver_common::claude`]), or as a fourth, a Google key:
//!
//! - A Claude plan: Claude Code's own `claude auth login`. The canvas calls Claude through
//!   Claude Code, which keeps what its sign-in gives. Offered only where Claude Code is here.
//! - An Anthropic API key, kept by the runtime as `ANTHROPIC_API_KEY` on every host.
//! - A company's gateway: `ANTHROPIC_BASE_URL`, and its key as `ANTHROPIC_AUTH_TOKEN` or
//!   `ANTHROPIC_API_KEY`, once one `GET /v1/models` with it did not refuse it.
//! - A Google API key for Gemini, kept by the runtime as `GEMINI_API_KEY` on every host, once
//!   one `GET /v1beta/models` with it did not refuse it ([`crate::gemini::check`]). Where no
//!   Anthropic access is here, the canvas runs its Gemini 4 models on it.
//!
//! A key or a gateway outranks a plan in the canvas, so from protocol 15 each `done` unsets
//! the variables of the ways it replaces.

use std::collections::BTreeMap;
use std::path::Path;

use steery_driver_common::login::Waiting;
use steery_driver_common::{anthropic, claude, gateway};
use steery_sdk::Error;
use steery_sdk::wire::harness::{Field, Give, Given, Need, NeedLink, Way};

use crate::access::{GOOGLE_KEYS, Google};
use crate::gemini::Checked;

/// The need, by its id in every plan.
pub const NEED: &str = "sign-in";
/// How the canvas's lines name it.
const CANVAS: &str = "Canvas";
/// The Google key's way, by its id in every plan.
const GOOGLE_WAY: &str = "google-api-key";
/// The field the Google key is typed in.
const GOOGLE_FIELD: &str = "key";
/// Where a Google key is made, as https://aistudio.google.com/docs/api-key.md names it.
const GOOGLE_KEYS_PAGE: &str = "https://aistudio.google.com/apikey";

/// The need, where the canvas is here and not signed in: `line` is the canvas's own why.
pub fn need(line: Option<String>, claude: bool) -> Need {
    let mut ways = Vec::new();
    if claude {
        ways.push(claude::plan_way(
            "Claude Code's own sign-in. The canvas calls Claude through Claude Code. This host \
             keeps it. Each new host asks again."
                .into(),
        ));
    }
    ways.push(anthropic::way(
        "Your Claude Console account pays for each token, on every host. The canvas uses the \
         key in place of a Claude plan."
            .into(),
    ));
    ways.push(claude::gateway_way(
        "For a company that sends Claude through its own gateway. Every host uses this \
         address and key."
            .into(),
    ));
    ways.push(google_way());
    Need {
        id: NEED.into(),
        title: "Sign the canvas in to Claude or Gemini?".into(),
        line: line
            .filter(|line| !line.trim().is_empty())
            .unwrap_or_else(|| {
                "The canvas is not signed in to Claude or Gemini on this host.".into()
            }),
        ways,
    }
}

/// The sign-in a person asked to give again, where the canvas is signed in already.
pub fn change(claude: bool) -> Need {
    Need {
        title: "Change how the canvas signs in to Claude or Gemini?".into(),
        line: "The canvas is signed in on this host. Pick a new way to sign in.".into(),
        ..need(None, claude)
    }
}

/// The Google key's way: the key from Google AI Studio.
fn google_way() -> Way {
    Way {
        id: GOOGLE_WAY.into(),
        label: "Use your Google API key for Gemini".into(),
        about: Some(
            "Your Google AI Studio account pays for each token, on every host. The canvas runs \
             its Gemini models on it where no Claude sign-in is here."
                .into(),
        ),
        link: Some(NeedLink {
            label: "Create a key".into(),
            url: GOOGLE_KEYS_PAGE.into(),
            fills: None,
        }),
        fields: vec![Field {
            name: GOOGLE_FIELD.into(),
            label: "API key".into(),
            about: None,
            secret: true,
        }],
        ends_at: None,
    }
}

/// What `values` give by [`google_way`]: the key as `GEMINI_API_KEY`, once Gemini has not
/// refused it. Where Gemini said nothing of the key, the line says it was not checked.
async fn google_given(values: &BTreeMap<String, String>) -> Result<Given, Error> {
    let key = values.get(GOOGLE_FIELD).map_or("", |key| key.trim());
    if key.is_empty() {
        return Err(refused("Paste your Gemini API key"));
    }
    if key.chars().any(char::is_control) {
        return Err(refused("A Gemini API key has no line break"));
    }
    let line = match Google::new(key.to_owned()).tried().await {
        Checked::Taken => "The canvas uses your Google API key for Gemini".to_owned(),
        Checked::Refused(notice) => return Err(refused(notice)),
        Checked::Unchecked(why) => format!(
            "The canvas uses your Google API key for Gemini. Steery did not check the key: {}.",
            why.trim_end_matches('.')
        ),
    };
    Ok(Given::Done {
        line,
        env: BTreeMap::from([(GOOGLE_KEYS[0].to_owned(), key.to_owned())]),
        unset: Vec::new(),
    })
}

/// The `done` of the plan's own sign-in: the key and the gateway are unset, since the
/// canvas uses them before a plan.
fn signed_in(unsets: bool) -> Given {
    Given::Done {
        line: "The canvas runs on your Claude plan on this host".into(),
        env: BTreeMap::new(),
        unset: match unsets {
            true => [anthropic::VARIABLE, claude::AUTH_TOKEN, claude::BASE_URL]
                .map(str::to_owned)
                .into(),
            false => Vec::new(),
        },
    }
}

/// The sign-in started here and waiting for its person.
#[derive(Default, Clone)]
pub struct SignIns(Waiting);

impl SignIns {
    /// `needs/give`. `unsets` is whether the driver picked protocol 15 or newer. A `done`
    /// forgets the last answer of the sign-in probe.
    pub async fn give(&self, home: &Path, give: Give, unsets: bool) -> Result<Given, Error> {
        if give.need != NEED {
            return Err(no_way(format!("the canvas has no need {} here", give.need)));
        }
        let given = match give.way.as_str() {
            anthropic::WAY => {
                self.0.end();
                let outranked: &[&str] = match unsets {
                    true => &[claude::BASE_URL, claude::AUTH_TOKEN],
                    false => &[],
                };
                anthropic::give(
                    &give.values,
                    "The canvas uses your Anthropic API key",
                    outranked,
                )?
            }
            gateway::WAY => {
                self.0.end();
                let unset: Option<&[&str]> = unsets.then_some(&[][..]);
                claude::gateway_given(&give.values, CANVAS, unset).await?
            }
            GOOGLE_WAY => {
                self.0.end();
                google_given(&give.values).await?
            }
            claude::PLAN_WAY => {
                self.0.end();
                let binary = crate::home::claude(home).ok_or_else(|| {
                    Error::refused(
                        steery_sdk::refusal::Word::NoBinary,
                        "Claude Code is not installed here",
                    )
                })?;
                claude::start(&binary, &self.0).await?
            }
            claude::PLAN_RETURN => {
                claude::returned(&self.0, &give.values).await?;
                signed_in(unsets)
            }
            way => return Err(no_way(format!("the canvas has no sign-in way {way}"))),
        };
        if matches!(given, Given::Done { .. }) {
            crate::setup::SIGNED.forget();
        }
        Ok(given)
    }
}

/// A need or way that the harness does not offer here: the person picked what it cannot do.
fn no_way(line: impl Into<String>) -> Error {
    Error::refused(steery_sdk::refusal::Word::SelectionUnsupported, line)
}

fn refused(line: impl Into<String>) -> Error {
    steery_driver_common::outcome::unclassified(line)
}
