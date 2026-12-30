//! `mcp/list`: the MCP servers the harness loads, from the `mcp.json` files it reads itself.
//!
//! - omp, in the order it ranks them: a folder's `.omp/mcp.json` and `.omp/.mcp.json`, then
//!   the agent folder's `mcp.json` and `.mcp.json`, then the folder's own `mcp.json` and
//!   `.mcp.json`; the first entry of a name decides it. An entry `enabled: false` is off
//!   unless the agent folder's `enabledServers` names it; `disabledServers` there turns a
//!   server off whatever its source. `mcp.enableProjectConfig: false` in its `config.yml`
//!   drops every file of the folder.
//! - pi: the agent folder's `mcp.json`, and a folder's `.pi/mcp.json` ahead of it where the
//!   agent folder's `trust.json` trusts that folder.
//!
//! Neither list is complete: omp also reads other tools' configuration, plugins and
//! extension packages, and a pi extension may register a server of its own.

use std::path::{Path, PathBuf};

use serde_json::Value;
use steery_driver_common::mcp::{self, Servers};
use steery_sdk::wire::harness::{McpList, McpServer, McpServers};

use crate::Harness;
use crate::harness::{OMP_CONFIG, omp_setting};

/// The servers a conversation of `harness`, whose agent folder is `root`, loads: in
/// `asked.cwd`, or everywhere. Includes Steery's staged `<config>` MCP server in `servers`
/// while partitioning host-local servers into `ambient`.
pub fn list(harness: Harness, root: &Path, config: &Path, asked: McpList) -> McpServers {
    let cwd = asked.cwd.as_deref();
    let (files, overrides) = match harness {
        Harness::Omp => (
            omp(root, cwd),
            vec![root.join("mcp.json"), root.join(".mcp.json")],
        ),
        Harness::Pi => (pi(root, cwd), Vec::new()),
    };
    let overrides: Vec<Value> = overrides
        .iter()
        .filter_map(|file| mcp::json(file))
        .collect();
    let listed = |key| {
        overrides
            .iter()
            .flat_map(move |config| mcp::names(config, key))
    };
    let enabled: Vec<&str> = listed("enabledServers").collect();
    let mut servers = Servers::default();
    for config in files.iter().filter_map(|file| mcp::json(file)) {
        for (name, entry) in mcp::entries(&config) {
            let on = entry.get("enabled").and_then(Value::as_bool) != Some(false)
                || enabled.contains(&name);
            servers.add(name, entry, on);
        }
    }
    for name in listed("disabledServers") {
        servers.off(name);
    }
    let mut watch = files;
    let staged = match harness {
        Harness::Omp => {
            watch.extend(OMP_CONFIG.map(|name| root.join(name)));
            let staged_path = config.join("extension/omp-pkg/.mcp.json");
            let staged = mcp::staged_steery(&staged_path);
            watch.push(staged_path);
            staged
        }
        Harness::Pi => {
            watch.push(root.join("trust.json"));
            let pointer = config.join("extension/pi");
            watch.push(pointer.clone());
            pi_staged_steery(&pointer, &mut watch)
        }
    };
    mcp::split_bare_engine(servers.on(), staged, false, watch)
}

/// Extract Steery's MCP URL from pi's staged extension copy named by `<config>/extension/pi`.
fn pi_staged_steery(pointer: &Path, watch: &mut Vec<PathBuf>) -> Option<McpServer> {
    let target = std::fs::read_to_string(pointer).ok()?;
    let target = target.trim();
    if target.is_empty() {
        return None;
    }
    let copy_path = PathBuf::from(target);
    watch.push(copy_path.clone());
    let source = std::fs::read_to_string(&copy_path).ok()?;
    const MARKER: &str = "const MCP: Record<string, unknown> = entry(";
    let after = source.split_once(MARKER)?.1;
    let end = after.find(");")?;
    let raw_json: String = serde_json::from_str(after[..end].trim()).ok()?;
    let parsed: Value = serde_json::from_str(&raw_json).ok()?;
    let url = parsed
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())?;
    Some(McpServer::new("steery", Some(url)))
}

/// omp's files, the one it ranks highest first.
fn omp(root: &Path, cwd: Option<&Path>) -> Vec<PathBuf> {
    let projects = omp_setting(root, "mcp", "enableProjectConfig").as_deref() != Some("false");
    let cwd = cwd.filter(|_| projects);
    let mut files = Vec::new();
    if let Some(cwd) = cwd {
        files.extend([cwd.join(".omp/mcp.json"), cwd.join(".omp/.mcp.json")]);
    }
    files.extend([root.join("mcp.json"), root.join(".mcp.json")]);
    if let Some(cwd) = cwd {
        files.extend([cwd.join("mcp.json"), cwd.join(".mcp.json")]);
    }
    files
}

/// pi's files, the one it ranks highest first: a folder's own only where `trust.json`
/// says `true` of exactly that folder.
fn pi(root: &Path, cwd: Option<&Path>) -> Vec<PathBuf> {
    let trusted = |cwd: &Path| {
        mcp::json(&root.join("trust.json"))
            .and_then(|decisions| {
                decisions.as_object().map(|decisions| {
                    decisions.iter().any(|(folder, trusted)| {
                        trusted.as_bool() == Some(true) && Path::new(folder) == cwd
                    })
                })
            })
            .unwrap_or(false)
    };
    let mut files = Vec::new();
    if let Some(cwd) = cwd.filter(|cwd| trusted(cwd)) {
        files.push(cwd.join(".pi/mcp.json"));
    }
    files.push(root.join("mcp.json"));
    files
}
