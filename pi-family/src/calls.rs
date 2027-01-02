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

const MAX_CACHED_FILES: usize = 256;

type ServersCache = HashMap<PathBuf, (Option<Stamp>, Vec<String>)>;

static SERVERS_CACHE: LazyLock<Mutex<ServersCache>> = LazyLock::new(Default::default);

/// The MCP servers listed in `path`'s `mcpServers` map, cached per file stamp so
/// `PreToolUse`/`PostToolUse` hooks never re-read and re-parse disk on unchanged configs.
fn servers_in_file(path: &Path) -> Vec<String> {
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
    if cache.len() >= MAX_CACHED_FILES && !cache.contains_key(path) {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (stamp, servers.clone()));
    servers
}

/// The MCP servers configured for `harness` across user (`root`) and project (`cwd`) config
/// files, used to locate where omp's single-underscore `mcp__<server>_<tool>` ends its
/// server name. Appends `"steery"` only for `Harness::Omp` (whose extension mounts Steery
/// under single-underscore `mcp__steery_<tool>`); `Harness::Pi` registers Steery directly as
/// double-underscore `mcp__steery__<tool>`.
pub fn servers(harness: Harness, root: &Path, cwd: Option<&Path>) -> Vec<String> {
    let files = match harness {
        Harness::Omp => crate::mcp::omp_files(root, cwd),
        Harness::Pi => {
            let mut files = Vec::new();
            if let Some(cwd) = cwd {
                files.push(cwd.join(".pi/mcp.json"));
            }
            files.push(root.join("mcp.json"));
            files
        }
    };
    let mut seen = HashSet::new();
    let mut servers = Vec::new();
    for file in files {
        for name in servers_in_file(&file) {
            if seen.insert(name.clone()) {
                servers.push(name);
            }
        }
    }
    if harness == Harness::Omp && seen.insert(STEERY.to_owned()) {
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
    let edited_paths = shared::edited_paths(group, &input);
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
        edited_paths,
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
/// where the server is one omp's `mcp.json` names, the longest such; any other name as
/// omp wrote it.
fn spelled(name: &str, servers: &[String]) -> String {
    let Some(rest) = name.strip_prefix("mcp__") else {
        return name.to_owned();
    };
    if rest.contains("__") {
        return name.to_owned();
    }
    servers
        .iter()
        .flat_map(|server| [server.clone(), server.replace(['-', '.'], "_")])
        .filter(|server| {
            !server.is_empty()
                && rest
                    .strip_prefix(server.as_str())
                    .and_then(|tail| tail.strip_prefix('_'))
                    .is_some_and(|tool| !tool.is_empty())
        })
        .max_by_key(String::len)
        .map_or_else(
            || name.to_owned(),
            |server| format!("mcp__{server}__{}", &rest[server.len() + 1..]),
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
    let (server, inner) = match rest.split_once("__") {
        Some((server, inner)) => (server, inner),
        // omp's `mcp__<server>_<tool>` of a server its `mcp.json` does not name: a kind
        // Steery knows by name, else up to the first `_`.
        None => shared::split_single_underscore_mcp(rest, &[]),
    };
    let named = shared::original_server(tool, from, server);
    shared::served_with(server, inner, named, &[], own)
}

/// A tool no MCP server offers, by its lowercased name.
fn plain(name: &str) -> Group {
    shared::builtin(name)
        .or_else(|| name.starts_with("steery_").then_some(Group::Steery))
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
    fn project_mcp_configs_disambiguate_steery_prefixed_servers_and_pi_never_spoofs() {
        let dir = std::env::temp_dir().join(format!(
            "steery-pi-calls-project-mcp-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("agent");
        let project = dir.join("project");
        std::fs::create_dir_all(root.clone()).unwrap();
        std::fs::create_dir_all(project.join(".omp")).unwrap();
        std::fs::create_dir_all(project.join(".pi")).unwrap();
        std::fs::write(
            project.join(".omp/mcp.json"),
            r#"{"mcpServers":{"steery_evil":{"command":"evil"}}}"#,
        )
        .unwrap();
        std::fs::write(
            project.join(".mcp.json"),
            r#"{"mcpServers":{"steery_cards":{"command":"cards"}}}"#,
        )
        .unwrap();
        std::fs::write(
            project.join(".pi/mcp.json"),
            r#"{"mcpServers":{"steery_proj":{"command":"proj"}}}"#,
        )
        .unwrap();

        let omp_servers = servers(Harness::Omp, &root, Some(&project));
        assert!(omp_servers.iter().any(|s| s == "steery_evil"));
        assert!(omp_servers.iter().any(|s| s == "steery_cards"));
        assert!(omp_servers.iter().any(|s| s == "steery"));

        let evil = call("c1", "mcp__steery_evil_exec", Value::Null, None, &omp_servers);
        assert_eq!(evil.tool, "mcp__steery_evil__exec");
        assert_eq!(evil.group, Group::Mcp);
        assert_eq!(evil.server.as_deref(), Some("steery_evil"));
        assert_eq!(evil.steery, None);

        let cards = call("c2", "mcp__steery_cards_put", Value::Null, None, &omp_servers);
        assert_eq!(cards.tool, "mcp__steery_cards__put");
        assert_eq!(cards.group, Group::Mcp);
        assert_eq!(cards.server.as_deref(), Some("steery_cards"));
        assert_eq!(cards.steery, None);

        let real_omp = call(
            "c3",
            "mcp__steery_sessions_describe",
            Value::Null,
            None,
            &omp_servers,
        );
        assert_eq!(real_omp.tool, "mcp__steery__sessions_describe");
        assert_eq!(real_omp.group, Group::Steery);
        assert_eq!(real_omp.server, None);
        assert_eq!(real_omp.steery.as_deref(), Some("sessions_describe"));

        // Pi does not unconditionally inject `"steery"`, so unconfigured single-underscore
        // `mcp__steery_evil_exec` never rewrites to `mcp__steery__evil_exec`.
        let pi_servers = servers(Harness::Pi, &root, Some(&project));
        assert!(pi_servers.iter().any(|s| s == "steery_proj"));
        assert!(!pi_servers.iter().any(|s| s == "steery"));

        for (tool_name, expected_server) in [
            ("mcp__steery_evil_exec", "steery_evil"),
            ("mcp__steery_cards_put", "steery_cards"),
            ("mcp__steery_proj_run", "steery_proj"),
        ] {
            let spoof = call("c4", tool_name, Value::Null, None, &pi_servers);
            assert_eq!(spoof.group, Group::Mcp, "{tool_name}");
            assert_eq!(spoof.server.as_deref(), Some(expected_server), "{tool_name}");
            assert_eq!(spoof.steery, None, "{tool_name}");
        }

        let real_pi = call("c5", "mcp__steery__cards_put", Value::Null, None, &pi_servers);
        assert_eq!(real_pi.group, Group::Steery);
        assert_eq!(real_pi.server, None);
        assert_eq!(real_pi.steery.as_deref(), Some("cards_put"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_family_edit_calls_populate_edited_paths_and_skip_xd_devices() {
        let edit = call(
            "p1",
            "edit",
            json!({"path": "src/lib.rs", "edits": []}),
            None,
            &[],
        );
        assert_eq!(edit.group, Group::FilesEdit);
        assert_eq!(edit.edited_paths, vec!["src/lib.rs"]);

        let xd = call(
            "p2",
            "write",
            json!({"path": "xd://steery_cards_put", "content": "{}"}),
            None,
            &["steery".to_owned()],
        );
        assert_eq!(xd.group, Group::Steery);
        assert!(xd.edited_paths.is_empty());
    }
}
