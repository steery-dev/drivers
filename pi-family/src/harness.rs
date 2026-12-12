//! The two harnesses of the pi family, and everything that tells them apart: their names,
//! where each keeps its files, and what Steery reads of each.
//!
//! omp is a fork of pi. Both write the same transcript tree, run the same plugin, read
//! the same `PI_*` variables for their folders and run kept in their RPC mode; what differs
//! is said here once, and every other module asks.

use std::path::{Path, PathBuf};

use steery_driver_common::program::{
    ask, executable, helper, lacks, on_path, others_note, release_within,
};
use steery_sdk::wire::{self, harness};

/// A harness of the pi family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Harness {
    Omp,
    Pi,
}

impl Harness {
    /// The driver's id, which is the harness's executable.
    pub fn id(self) -> &'static str {
        match self {
            Self::Omp => "omp",
            Self::Pi => "pi",
        }
    }

    /// Its name as a person reads it.
    pub fn label(self) -> &'static str {
        self.id()
    }

    /// Its name on a tile.
    pub fn short(self) -> &'static str {
        self.id()
    }

    /// Its colour on a tile.
    pub fn tint(self) -> &'static str {
        match self {
            Self::Omp => "#6e62a8",
            Self::Pi => "#2e8c80",
        }
    }

    /// The package its processes run from, as a path component of a JavaScript runtime's
    /// argument.
    fn package(self) -> &'static str {
        match self {
            Self::Omp => "@oh-my-pi",
            Self::Pi => "pi-coding-agent",
        }
    }

    /// The oldest release this driver speaks to: the first that accepts every flag the driver
    /// passes. omp 18.13.0 is the first that knows `--no-context-files`, which a bare turn
    /// passes ([`crate::drive`]'s `bared`); an older omp exits 2 on it before it opens a
    /// session. 18.4.12 was the first that dials Steery's door from every process, writes the
    /// run's end the plugin reads and classifies a context overflow. pi 1.0.0 is the first
    /// with the extension events and `registerMcpServer` the plugin needs, and knows every
    /// flag passed.
    fn minimum(self) -> &'static str {
        match self {
            Self::Omp => "18.13.0",
            Self::Pi => "1.0.0",
        }
    }

    /// How an agent in this harness learns its conversation's id, as Steery's skill says it:
    /// from Steery's paragraph, which the plugin puts beside the person's messages.
    fn knowing(self) -> &'static str {
        match self {
            Self::Omp => {
                "Steery's paragraph beside your person's messages names the identifier as\n\
                 `harness` and `external_id`. Send exactly those values. omp gives no identifier\n\
                 of its own, and no variable in your environment holds it. If no paragraph named\n\
                 an identifier, you have no identifier: describe nothing."
            }
            Self::Pi => {
                "Steery's paragraph beside your person's messages names the identifier as\n\
                 `harness` and `external_id`. Send exactly those values. Every shell that pi\n\
                 starts for you has `PI_SESSION_ID` in its environment, and that variable always\n\
                 holds the same `external_id` value. pi names the file of this conversation from\n\
                 it. A person can disable the variable. If no paragraph named an identifier and\n\
                 the variable is unset or empty, you have no identifier. Do not use a different\n\
                 identifier: describe nothing."
            }
        }
    }

    /// What a person does at the machine to log in, read on their phone. omp has a terminal
    /// counterpart of `/login` (`omp login`: "Log in to a model provider (terminal
    /// counterpart of /login)"). pi has none (its commands are `install`, `remove`,
    /// `uninstall`, `update`, `list`, `config`, `auth`, `mcp`; `auth` prints credentials and
    /// checks readiness), so its login is typed inside it.
    fn sign_in(self) -> &'static str {
        match self {
            Self::Omp => "run `omp login` in a terminal",
            Self::Pi => "run `pi` in a terminal and type /login in it",
        }
    }

    /// The harness as Steery reads it, under the protocol picked.
    pub fn info(self, protocol: u32) -> wire::HarnessInfo {
        wire::HarnessInfo {
            levels: wire::Level::ALL.to_vec(),
            minimum: Some(wire::Minimum {
                release: self.minimum().into(),
                update: Some(format!("{} update", self.id())),
            }),
            sign_in: Some(self.sign_in().into()),
            knowing: self.knowing().into(),
            taste: None,
            lines: wire::Lines::Agent,
            hosted: Default::default(),
            transcript: Some(
                "One JSON record on each line. A `session` header comes first. Then come entries \
                 with `id` and `parentId`, and their `message.role` is `user`, `assistant` or \
                 `toolResult`. The chain of parents of the last entry is the conversation."
                    .into(),
            ),
            identity: wire::Identity {
                executables: match self {
                    Self::Omp => vec!["omp".into()],
                    // pi renames its process `pi`, and `pi-rpc` in RPC mode.
                    Self::Pi => vec!["pi".into(), "pi-rpc".into()],
                },
                package: Some(self.package().into()),
                // pi puts `PI_SESSION_ID` only on the shells its agent runs, never on its
                // own process, so the variable inherited by a pi names no lead.
                session_variable: None,
                // The extension registers the MCP entry per session with headers naming
                // it, so a call's `_meta` is not read.
                call_meta: None,
            },
            setup: wire::SetupFacts {
                skill: wire::SkillAt::Prompt,
                cuts_tool_text: false,
                call_bound: None,
            },
            reader: Some(wire::ReaderFacts {
                sealed: wire::Sealed {
                    tools: true,
                    // omp's MCP servers arrive through discovery, which no switch for one
                    // run turns off; pi's reader turns its MCP extension off.
                    mcp: self == Self::Pi,
                    instructions: true,
                    // pi's providers may come from extensions, so its reader keeps them.
                    extensions: self == Self::Omp,
                    history: true,
                },
                known: Vec::new(),
                // Told no model, omp runs its own default; pi's reader is always given one.
                unnamed: self == Self::Omp,
            }),
            facts: wire::HarnessFacts {
                // The driver sends no `sessions/touched`: the runtime sweeps its sessions.
                touches: false,
                // pi continues a conversation by its transcript (`--session <file>`).
                by_file: self == Self::Pi,
                resumes_in_place: true,
                forks_beside: true,
                // pi resumes on the model that answered last; omp on the model its last
                // `model_change` names, and writes none for `--model` given to a
                // conversation it already has. Neither writes `--thinking` given to one.
                keeps: wire::Keeps {
                    model: self == Self::Pi,
                    thinking: false,
                },
                door: Some(harness::LiveDoor::Plugin),
                checks_idle: true,
                // Neither makes a worktree for a turn, so the driver makes one where omp
                // keeps its own (`drive::start`).
                worktrees: true,
                acts: vec![
                    harness::Act::Continue,
                    harness::Act::Fork,
                    harness::Act::New,
                ],
            },
            hooks: self.hooks(protocol),
            bare: steery_driver_common::program::bare(protocol),
            // Neither harness takes a conversation id it is given: `start`'s `session_key`
            // goes to no harness.
            preset: false,
            // `stop`, `say` and `pick` are the plugin door's, which the runtime speaks itself.
            methods: {
                use steery_sdk::method;
                steery_driver_common::capacity::methods(&[
                    method::OUTCOME,
                    method::SETUP_PLAN,
                    method::NEEDS_GIVE,
                    method::SESSIONS_LIST,
                    method::SESSIONS_LOCATE,
                    method::SESSIONS_READ,
                    method::SESSIONS_FOLD,
                    method::MCP_LIST,
                    method::HOOK_READ,
                    method::HELD,
                    method::IDLE,
                    method::CAPACITY,
                    method::START,
                    method::TURN_READ,
                    method::RECEIPT_MARK,
                    method::RECEIPT_FIND,
                    method::READER,
                    method::TERMINAL,
                ])
            },
        }
    }

    /// The harness's moments under the protocol `picked`, as Steery's plugin says them over
    /// the door: `session_start` (and a fresh context after a compaction), `before_agent_start`,
    /// `tool_call`, `tool_result`, the turn's end and `session_shutdown`. The plugin adds a
    /// paragraph beside the person's words where they arrive; in omp also a line beside a
    /// shell command's result through `tool_call`, and a paragraph for a sub-agent's own copy
    /// at a call's result. A turn's end is kept going through the door's `settle`, not a
    /// moment. Neither harness cuts a paragraph: no hook says `room`.
    fn hooks(self, picked: u32) -> Vec<harness::Hook> {
        use harness::{HookKind as Kind, Says};
        let omp = self == Self::Omp;
        let prompt = match steery_driver_common::program::words(picked) {
            true => vec![Says::Context],
            false => vec![Says::Context, Says::Notice],
        };
        [
            ("SessionStart", Kind::SessionStart, Vec::new()),
            ("UserPromptSubmit", Kind::Prompt, prompt),
            (
                "PreToolUse",
                Kind::BeforeCall,
                if omp { vec![Says::Calls] } else { Vec::new() },
            ),
            (
                "PostToolUse",
                Kind::AfterCall,
                if omp { vec![Says::Working] } else { Vec::new() },
            ),
            ("Stop", Kind::TurnEnd, Vec::new()),
            ("SessionEnd", Kind::SessionEnd, Vec::new()),
        ]
        .into_iter()
        .map(|(event, kind, says)| harness::Hook {
            event: event.into(),
            kind,
            via: harness::Via::Door,
            says,
            waits: None,
            env: Vec::new(),
            keeps: None,
            room: None,
        })
        .collect()
    }

    /// The harness's active agent folder: `PI_CODING_AGENT_DIR`, else for pi `~/.pi/agent`,
    /// and for omp `<base>/agent`, moved to `profiles/<name>/agent` under `OMP_PROFILE` or
    /// `PI_PROFILE`.
    pub fn root(self, home: &Path) -> Result<PathBuf, String> {
        if let Some(dir) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
            return absolute(PathBuf::from(dir));
        }
        if self == Self::Pi {
            return Ok(self.default_root(home));
        }
        let base = self.base(home)?;
        let profile = std::env::var_os("OMP_PROFILE")
            .or_else(|| std::env::var_os("PI_PROFILE"))
            .filter(|v| !v.is_empty());
        Ok(match profile {
            Some(name) => base.join("profiles").join(name).join("agent"),
            None => base.join("agent"),
        })
    }

    /// omp's config folder: `PI_CONFIG_DIR`, else `~/.omp`. omp reads the first of several
    /// roots first; guessing among the rest would read the wrong one. pi's is its agent
    /// folder's parent.
    pub fn base(self, home: &Path) -> Result<PathBuf, String> {
        if self == Self::Pi {
            return Ok(home.join(".pi"));
        }
        match std::env::var_os("PI_CONFIG_DIR").filter(|v| !v.is_empty()) {
            Some(value) => absolute(PathBuf::from(
                value
                    .to_str()
                    .ok_or("PI_CONFIG_DIR is not UTF-8")?
                    .split(',')
                    .next()
                    .unwrap_or_default(),
            )),
            None => Ok(home.join(".omp")),
        }
    }

    /// The agent folder where no variable moves it.
    pub fn default_root(self, home: &Path) -> PathBuf {
        match self {
            Self::Omp => home.join(".omp/agent"),
            Self::Pi => home.join(".pi/agent"),
        }
    }

    /// The other harness of the family.
    pub fn other(self) -> Self {
        match self {
            Self::Omp => Self::Pi,
            Self::Pi => Self::Omp,
        }
    }

    /// The folder the harness's own installer writes it to — omp's `PI_INSTALL_DIR`, else
    /// `~/.local/bin`; pi's agent folder's `bin` — which a shell that has not read its
    /// profile since may not have on `PATH`.
    fn installer_folder(self) -> Option<PathBuf> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(match self {
            Self::Omp => std::env::var_os("PI_INSTALL_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/bin")),
            Self::Pi => self.root(&home).ok()?.join("bin"),
        })
    }

    /// The harness's executable: the first on `PATH`, else the one in its installer's folder
    /// ([`Self::installer_folder`]).
    pub fn binary(self) -> Option<PathBuf> {
        on_path(self.id()).or_else(|| executable(self.installer_folder()?.join(self.id())))
    }

    /// A line for a person where the harness is installed in more than one place: which
    /// one Steery runs and which it does not.
    pub fn others_note(self, used: &Path) -> Option<String> {
        others_note(
            self.id(),
            self.id(),
            self.installer_folder().as_deref(),
            used,
        )
    }

    /// The harness's own installer, where what it needs is here: omp's prebuilt binary
    /// into `~/.local/bin`, and pi's, which installs its npm package, into a folder on
    /// `PATH` or its agent folder's `bin`. pi's installer needs Node.js 22.19 or newer and
    /// npm, and without them exits 0 having installed nothing, so it is offered only where
    /// both are here. Where it is not offered, why, in one line (`Planned::refused`).
    pub async fn install(self) -> Result<harness::Install, String> {
        let (line, into) = match self {
            Self::Omp => (
                "curl -fsSL https://omp.sh/install | sh -s -- --binary",
                "omp's own installer. It installs the prebuilt binary into ~/.local/bin",
            ),
            Self::Pi => (
                "curl -fsSL https://pi.dev/install.sh | sh",
                "pi's own installer. It installs the npm package into a folder on PATH or \
                 ~/.pi/agent/bin",
            ),
        };
        let mut why: Vec<String> = lacks(&["sh", "curl"]).into_iter().collect();
        if self == Self::Pi {
            let mut parts: Vec<String> = Vec::new();
            if on_path("npm").is_none() {
                parts.push("`npm` is not on PATH".into());
            }
            parts.extend(node_lacks().await);
            if !parts.is_empty() {
                why.push(format!(
                    "needs Node.js 22.19 or newer and npm ({})",
                    parts.join("; ")
                ));
            }
        }
        if !why.is_empty() {
            return Err(format!("{}'s installer {}", self.id(), why.join(", and ")));
        }
        Ok(harness::Install {
            argv: vec!["sh".into(), "-c".into(), line.into()],
            about: format!("{into}: {line}"),
        })
    }

    /// The executable, or `no-binary`.
    pub fn need_binary(self) -> Result<PathBuf, steery_sdk::Error> {
        self.binary().ok_or_else(|| {
            steery_sdk::Error::refused(
                steery_sdk::refusal::Word::NoBinary,
                format!("{} is not installed here", self.id()),
            )
        })
    }
}

fn absolute(path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(format!("{} must be an absolute path", path.display()))
    }
}

/// omp's settings files in its agent folder `root`, the one it reads first first. omp
/// writes `config.yml`, but where only `config.yaml` stands it reads that and goes on
/// writing it (`MAIN_CONFIG_FILENAMES`, `Settings`' load, in omp's own code), so both are
/// real.
pub const OMP_CONFIG: [&str; 2] = ["config.yml", "config.yaml"];

/// A YAML text as JSON, read as omp's own parser (`Bun.YAML.parse`) reads it: a key given
/// twice keeps its last value, a key that is no string (`8080:`) is its text, and merge keys
/// (`<<: *anchor`) give what the map does not give itself. None where it does not parse.
pub fn yaml(text: &str) -> Option<serde_json::Value> {
    use serde::Deserialize as _;
    Loose::deserialize(serde_yaml_ng::Deserializer::from_str(text))
        .ok()
        .map(|loose| loose.0)
}

/// A YAML value as [`yaml`] reads it.
struct Loose(serde_json::Value);

impl<'de> serde::Deserialize<'de> for Loose {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(LooseVisitor)
    }
}

struct LooseVisitor;

impl<'de> serde::de::Visitor<'de> for LooseVisitor {
    type Value = Loose;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("any YAML value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Loose, E> {
        Ok(Loose(value.into()))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Loose, E> {
        Ok(Loose(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Loose, E> {
        Ok(Loose(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Loose, E> {
        Ok(Loose(serde_json::Number::from_f64(value).map_or(
            serde_json::Value::Null,
            serde_json::Value::Number,
        )))
    }

    fn visit_str<E>(self, value: &str) -> Result<Loose, E> {
        Ok(Loose(value.into()))
    }

    fn visit_unit<E>(self) -> Result<Loose, E> {
        Ok(Loose(serde_json::Value::Null))
    }

    fn visit_none<E>(self) -> Result<Loose, E> {
        Ok(Loose(serde_json::Value::Null))
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<Loose, D::Error> {
        serde::Deserialize::deserialize(deserializer)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Loose, A::Error> {
        let mut items = Vec::new();
        while let Some(Loose(item)) = seq.next_element()? {
            items.push(item);
        }
        Ok(Loose(items.into()))
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Loose, A::Error> {
        let mut own = serde_json::Map::new();
        let mut merged = Vec::new();
        while let Some((Loose(key), Loose(value))) = map.next_entry()? {
            let key = match key {
                serde_json::Value::String(key) => key,
                other => other.to_string(),
            };
            match (key.as_str(), value) {
                ("<<", serde_json::Value::Object(from)) => merged.push(from),
                ("<<", serde_json::Value::Array(froms)) => {
                    merged.extend(froms.into_iter().filter_map(|from| match from {
                        serde_json::Value::Object(from) => Some(from),
                        _ => None,
                    }))
                }
                (_, value) => {
                    own.insert(key, value);
                }
            }
        }
        // The map's own keys first, then each merged map in its order.
        for from in merged {
            for (key, value) in from {
                own.entry(key).or_insert(value);
            }
        }
        Ok(Loose(own.into()))
    }

    /// A tagged value (`!env HOME`) is its value.
    fn visit_enum<A: serde::de::EnumAccess<'de>>(self, data: A) -> Result<Loose, A::Error> {
        use serde::de::VariantAccess as _;
        let (_, variant): (Loose, _) = data.variant()?;
        variant.newtype_variant()
    }
}

/// omp's `config.yml` in its agent folder `root` ([`OMP_CONFIG`]); none where there is none
/// or it does not parse.
fn omp_config(root: &Path) -> Option<serde_json::Value> {
    yaml(
        &OMP_CONFIG
            .iter()
            .find_map(|name| std::fs::read_to_string(root.join(name)).ok())?,
    )
}

/// The value omp's `config.yml` gives `key` in its top-level map `section`, as text
/// (`false` for a boolean false); none where it gives no scalar.
pub fn omp_setting(root: &Path, section: &str, key: &str) -> Option<String> {
    match omp_config(root)?.get(section)?.get(key)? {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Bool(value) => Some(value.to_string()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

/// The strings omp's `config.yml` lists under its top-level `key`; none where it lists none.
pub fn omp_list(root: &Path, key: &str) -> Option<Vec<String>> {
    let listed: Vec<String> = omp_config(root)?
        .get(key)?
        .as_array()?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect();
    (!listed.is_empty()).then_some(listed)
}

/// The oldest Node.js pi's installer accepts.
const PI_NODE: (u64, u64, u64) = (22, 19, 0);

/// Why pi's installer cannot run here, as a line a person reads: no `node` on `PATH`, a
/// `node` older than [`PI_NODE`], one whose `--version` failed (its exit), one that did not
/// start or name a release within the probe's time (a broken shim, a version manager
/// waiting on input), which is then killed, or one that names no release. None where `node`
/// is new enough.
async fn node_lacks() -> Option<String> {
    let Some(node) = on_path("node") else {
        return Some("`node` is not on PATH".into());
    };
    let mut command = helper(&node);
    command.arg("--version");
    let answer = match ask(command).await {
        Ok(answer) => answer,
        Err(why) => return Some(format!("`node --version` {why}")),
    };
    if answer.code != Some(0) {
        return Some(format!(
            "`node --version` exited {}",
            answer
                .code
                .map_or("by signal".to_owned(), |code| code.to_string())
        ));
    }
    let said = String::from_utf8_lossy(&answer.stdout).trim().to_owned();
    match release_within(&said) {
        None => Some(format!(
            "`node --version` said `{said}`, which names no release"
        )),
        Some(release) if release < PI_NODE => Some(format!("`node` is {said}")),
        Some(_) => None,
    }
}
