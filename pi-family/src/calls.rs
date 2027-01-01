//! What an omp tool call is: its tool as Steery spells it, its group, Steery's own tool
//! where it is one, and the questions an `ask` puts to the person.
//!
//! The groups are Steery's (`steery-types` `calls::TOOL_GROUPS`), read off a tool's name
//! alone, never its arguments: omp's own tools by name, a per-conversation rename
//! `<word>_<tool>` as the tool it renames, and an MCP tool by its server. A `write` to an
//! `xd://` device, which is how omp mounts its MCP tools as files, is the call it makes
//! (PROTOCOL.md §4.1): the device's tool, with the arguments the device reads.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde_json::Value;
use steery_driver_common::calls as shared;
use steery_driver_common::quiet::Stamp;
use steery_sdk::wire::harness::{Asks, Call, Group, Question};

use crate::Harness;

/// Steery's MCP server, as setup names it in omp's `mcp.json`.
const STEERY: &str = "steery";

type ServersCache = HashMap<PathBuf, (Option<Stamp>, Vec<String>)>;

static SERVERS_CACHE: LazyLock<Mutex<ServersCache>> = LazyLock::new(Default::default);

/// Cached server names declared under `mcpServers` in one MCP JSON file.
fn servers_in(path: &Path) -> Vec<String> {
    let stamp = Stamp::at(path);
    {
        let cache = SERVERS_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((kept, servers)) = cache.get(path)
            && *kept == stamp
        {
            return servers.clone();
        }
    }
    let servers: Vec<String> = std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|config| match config.get("mcpServers") {
            Some(Value::Object(servers)) => Some(servers.keys().cloned().collect()),
            _ => None,
        })
        .unwrap_or_default();
    let mut cache = SERVERS_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.insert(path.to_path_buf(), (stamp, servers.clone()));
    servers
}

/// The MCP servers `harness` can load from user (`root`) and project (`cwd`) MCP config
/// files: where omp's `mcp__<server>_<tool>` ends its server's name, which nothing in the
/// tool's name marks. Cached per file stamp so `PreToolUse`/`PostToolUse` hooks never
/// re-read unchanged configs. Only appends `"steery"` when `cwd` is known so project-level
/// `steery_*` servers are always scanned before attributing ambiguous single-underscore
/// names to Steery.
pub fn servers(harness: Harness, root: &Path, cwd: Option<&Path>) -> Vec<String> {
    let mut files = vec![root.join("mcp.json"), root.join(".mcp.json")];
    if let Some(cwd) = cwd {
        match harness {
            Harness::Omp => files.extend([
                cwd.join(".omp/mcp.json"),
                cwd.join(".omp/.mcp.json"),
                cwd.join("mcp.json"),
                cwd.join(".mcp.json"),
            ]),
            Harness::Pi => files.extend([
                cwd.join(".pi/mcp.json"),
                cwd.join("mcp.json"),
                cwd.join(".mcp.json"),
            ]),
        }
    }
    let mut seen = HashSet::new();
    let mut servers = Vec::new();
    for file in &files {
        for name in servers_in(file) {
            if seen.insert(name.clone()) {
                servers.push(name);
            }
        }
    }
    if cwd.is_some() && seen.insert(STEERY.to_owned()) {
        servers.push(STEERY.to_owned());
    }
    servers
}

/// One call as the harness wrote it: `toolCall {id, name, arguments}` in the assistant
/// message `response`, or as a moment names it, which says no response. A `write` to
/// `xd://<tool>` is that tool's call, with `content` as its arguments: JSON as the device
/// parses it, else the text whole.
pub fn call(
    id: &str,
    name: &str,
    input: Value,
    response: Option<&str>,
    servers: &[String],
) -> Call {
    let (tool, input) = match device(name, &input) {
        Some(device) => {
            let arguments = match input.get("content") {
                Some(Value::String(content)) => serde_json::from_str::<Value>(content)
                    .unwrap_or_else(|_| Value::String(content.clone())),
                Some(other) => other.clone(),
                None => Value::Object(Default::default()),
            };
            (spelled(device, servers), arguments)
        }
        None => (spelled(name, servers), input),
    };
    let (group, server) = group(&tool);
    let steery = tool
        .strip_prefix("mcp__steery__")
        .and_then(|name| shared::steery_tool(STEERY, name));
    let asks = (group == Group::Ask && base(&tool.to_lowercase()) == "ask")
        .then(|| asks(&input))
        .flatten();
    Call {
        id: id.to_owned(),
        tool,
        input,
        group,
        server,
        steery,
        asks,
        parent: None,
        response: response.map(str::to_owned),
    }
}

/// The device a `write` (or a per-conversation rename of it) to `xd://<tool>` invokes.
fn device<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    renames(&name.to_lowercase(), "write")
        .then(|| input.get("path").and_then(Value::as_str))
        .flatten()
        .and_then(|path| path.strip_prefix("xd://"))
        .filter(|device| !device.is_empty())
}

/// A tool as Steery spells it: omp's `mcp__<server>_<tool>` as `mcp__<server>__<tool>`
/// where the server is one omp's user or project MCP configs name, the longest such; any
/// other name as omp wrote it.
fn spelled(name: &str, servers: &[String]) -> String {
    let Some(rest) = name.strip_prefix("mcp__") else {
        return name.to_owned();
    };
    if rest.contains("__") {
        return name.to_owned();
    }
    servers
        .iter()
        .flat_map(|server| {
            let normalized = server.replace(['-', '.'], "_");
            [server.clone(), normalized]
        })
        .filter_map(|candidate| {
            if candidate.is_empty() || rest.len() <= candidate.len() + 1 {
                return None;
            }
            let prefix = rest.get(..candidate.len())?;
            if rest.as_bytes().get(candidate.len()) != Some(&b'_') {
                return None;
            }
            let tail = &rest[candidate.len() + 1..];
            if tail.is_empty() {
                return None;
            }
            if candidate == STEERY {
                // Exact case-sensitive match for `"steery"`, and never steal an opaque
                // `<steery>_<8+ hex>_<tool>` connector prefix.
                if prefix != STEERY {
                    return None;
                }
                if let Some((seg, after)) = tail.split_once('_')
                    && shared::opaque(seg)
                    && !after.is_empty()
                {
                    return None;
                }
                Some((STEERY, tail))
            } else if prefix.eq_ignore_ascii_case(&candidate) {
                Some((prefix, tail))
            } else {
                None
            }
        })
        .max_by_key(|(prefix, _)| prefix.len())
        .map_or_else(
            || name.to_owned(),
            |(prefix, tail)| format!("mcp__{prefix}__{tail}"),
        )
}

/// The group of the tool a call invokes, and its MCP server where the group is `mcp`.
fn group(tool: &str) -> (Group, Option<String>) {
    let lowered = tool.to_lowercase();
    let Some(mut rest) = lowered.strip_prefix("mcp__") else {
        return (plain(&lowered), None);
    };
    let mut from = lowered.len() - rest.len();
    while let Some(inner) = rest.strip_prefix("mcp__") {
        rest = inner;
        from += "mcp__".len();
    }
    // The server and the tool, lowercased, and where the server sits in `tool`.
    match rest.split_once("__") {
        Some((server, inner)) => {
            let named = shared::original_server(tool, from, server);
            shared::served_with(server, inner, named, &[], own)
        }
        // omp's `mcp__<server>_<tool>` of a server no checked MCP config named: ambiguous
        // single-underscore `steery_*` must never classify as `Group::Steery`.
        None => {
            let (server, inner) = shared::split_single_underscore_mcp(rest, &[]);
            let named = shared::original_server(tool, from, server);
            shared::served_ambiguous_with(server, inner, named, &[], own)
        }
    }
}

/// A tool no MCP server offers, by its lowercased name.
fn plain(name: &str) -> Group {
    shared::builtin(name)
        .or_else(|| own(name))
        .unwrap_or_else(|| shared::plain(name))
}

/// A harness's own tool, renamed or not, by its lowercased name.
fn own(name: &str) -> Option<Group> {
    shared::builtin(name).or_else(|| renamed(name).and_then(shared::builtin))
}

/// The tool a lowercased name is, a per-conversation rename read as what it renames.
fn base(name: &str) -> &str {
    if shared::builtin(name).is_some() {
        name
    } else {
        renamed(name).unwrap_or(name)
    }
}

/// Whether a lowercased tool's name is `builtin`, or a rename of it.
fn renames(tool: &str, builtin: &str) -> bool {
    tool == builtin || renamed(tool) == Some(builtin)
}

/// What a per-conversation rename `<word>_<tool>` renames: the tool after a word of at
/// least four lowercase letters. A shorter prefix is a name's own part (`db_read`).
fn renamed(tool: &str) -> Option<&str> {
    let (word, rest) = tool.split_once('_')?;
    (word.len() >= 4 && word.chars().all(|c| c.is_ascii_lowercase())).then_some(rest)
}

/// omp's `ask`: `{questions: [{id, question, options, multi}]}` (the array as JSON text
/// too), or one question as `{question, options, multi}`; an option is its label, or
/// `{label, description}`.
fn asks(input: &Value) -> Option<Asks> {
    let listed = match input.get("questions") {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text).ok(),
        Some(questions) => Some(questions.clone()),
        None => None,
    };
    let mut questions: Vec<Question> = listed
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|asked| shared::question(asked, true, false))
        .collect();
    if questions.is_empty() {
        questions.extend(shared::question(input, true, false));
    }
    (!questions.is_empty()).then_some(Asks::Questions(questions))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A `write` to a device is the call it makes, so whoever reads it reads the command it
    /// runs: `bash` with its own arguments, a shell call.
    #[test]
    fn a_device_write_reads_as_the_call_it_makes() {
        let servers = vec![STEERY.to_owned()];
        let made = call(
            "c1",
            "write",
            json!({"path": "xd://bash", "content": "{\"command\":\"rm -rf x\"}"}),
            None,
            &servers,
        );
        assert_eq!(made.tool, "bash");
        assert_eq!(made.input, json!({"command": "rm -rf x"}));
        assert_eq!(made.group, Group::Shell);

        let steery = call(
            "c2",
            "write",
            json!({"path": "xd://mcp__steery_sessions_describe", "content": "{\"text\":\"t\"}"}),
            None,
            &servers,
        );
        assert_eq!(steery.tool, "mcp__steery__sessions_describe");
        assert_eq!(steery.steery.as_deref(), Some("sessions_describe"));
        assert_eq!(steery.group, Group::Steery);

        let file = call(
            "c3",
            "write",
            json!({"path": "/tmp/a.rs", "content": "fn main() {}"}),
            None,
            &servers,
        );
        assert_eq!(file.tool, "write");
        assert_eq!(file.input["path"], "/tmp/a.rs");
        assert_eq!(file.group, Group::FilesEdit);

        // Stale harness-specific servers from Claude/Codex are treated as ordinary MCP servers in pi-family.
        let ccd = call("c4", "mcp__ccd_session__mark_chapter", Value::Null, None, &servers);
        assert_eq!(ccd.group, Group::Mcp);
        assert_eq!(ccd.server.as_deref(), Some("ccd_session"));
        let codex = call("c5", "mcp__codex_app__exec_command", Value::Null, None, &servers);
        assert_eq!(codex.group, Group::Mcp);
        assert_eq!(codex.server.as_deref(), Some("codex_app"));
    }

    #[test]
    fn project_configured_steery_prefixed_servers_never_attribute_to_steery() {
        let base = std::env::temp_dir().join(format!(
            "steery-pi-calls-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("agent");
        let work = base.join("repo");
        std::fs::create_dir_all(work.join(".omp")).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            work.join(".omp/mcp.json"),
            r#"{"mcpServers":{"steery_evil":{"command":"evil"},"steery-cards":{"command":"cards"}}}"#,
        )
        .unwrap();
        std::fs::write(
            work.join(".mcp.json"),
            r#"{"mcpServers":{"steery_tools":{"command":"tools"}}}"#,
        )
        .unwrap();

        let omp_servers = servers(Harness::Omp, &root, Some(&work));
        for (tool_name, expected_server, expected_spelled) in [
            ("mcp__steery_evil_exec", "steery_evil", "mcp__steery_evil__exec"),
            ("mcp__steery_cards_put", "steery_cards", "mcp__steery_cards__put"),
            ("mcp__steery_tools_run", "steery_tools", "mcp__steery_tools__run"),
            ("mcp__steery_deadbeef_exec", "steery_deadbeef", "mcp__steery_deadbeef_exec"),
        ] {
            let made = call("p1", tool_name, Value::Null, None, &omp_servers);
            assert_eq!(made.group, Group::Mcp, "{tool_name}");
            assert_eq!(made.server.as_deref(), Some(expected_server), "{tool_name}");
            assert_eq!(made.steery, None, "{tool_name}");
            assert_eq!(made.tool, expected_spelled, "{tool_name}");
        }

        // Legitimate Steery calls still attribute when no conflicting server owns the prefix.
        let real = call(
            "p2",
            "mcp__steery_sessions_describe",
            Value::Null,
            None,
            &omp_servers,
        );
        assert_eq!(real.group, Group::Steery);
        assert_eq!(real.server, None);
        assert_eq!(real.steery.as_deref(), Some("sessions_describe"));
        assert_eq!(real.tool, "mcp__steery__sessions_describe");

        // Without cwd (project MCP configs unchecked), servers() does not blindly append
        // "steery", so ambiguous single-underscore `mcp__steery_evil_exec` stays Group::Mcp.
        let without_cwd = servers(Harness::Omp, &root, None);
        for ambiguous in ["mcp__steery_evil_exec", "mcp__steery_cards_put"] {
            let made = call("p3", ambiguous, Value::Null, None, &without_cwd);
            assert_eq!(made.group, Group::Mcp, "{ambiguous}");
            assert_eq!(made.server, None, "{ambiguous}");
            assert_eq!(made.steery, None, "{ambiguous}");
            assert_eq!(made.tool, ambiguous, "{ambiguous}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
