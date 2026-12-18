//! `setup/plan`: what sets the harness up for Steery, each an entry the runtime writes and
//! records: Steery's skill, which the plugin puts whole into every turn's system prompt,
//! kept beside the plugin's copy in the runtime's config folder and never in the harness's
//! own skills folder, where the harness would list it a second time; Steery's plugin,
//! which is a loader in the harness's `extensions` folder and the copy of Steery's
//! extension it runs, kept in the runtime's config folder and named there; and Steery's MCP
//! server. omp reads that from its `mcp.json`; pi lets an extension register a server for
//! each conversation, so in pi the plugin carries it, with headers naming the conversation.
//! Neither runs hook commands: the plugin says the moments over the door.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use steery_driver_common::mcp;
use steery_driver_common::program::{release_within, version};
use steery_sdk::Error;
use steery_sdk::wire::harness::{Entry, Format, Found, Part, Planned, Setup};

use crate::Harness;

/// Steery's extension, as Steery writes it into the harness: the modules that dial the
/// runtime's door and say what the conversation is doing, by file name, `index.ts` the one
/// the loader runs (`build.rs`). What is this machine's sits in placeholders inside string
/// literals of `config.ts` alone, so the source stays valid as it stands.
const EXTENSION: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/extension.rs"));
/// The module of the extension that holds the placeholders.
const CONFIG: &str = "config.ts";
/// The file the harness loads: it runs the copy of the extension named in one file of the
/// runtime's, and moves every session onto a newer copy once one is named there.
const LOADER: &str = include_str!("../plugin/loader.ts");

/// Steery's MCP server, as the entries name it.
const SERVER: &str = "steery";

/// The extension path `drive::start` passes to `-e` for a Steery-started turn:
/// - for omp normal turns: `<config>/extension/omp-pkg` (a directory loaded as an OMP
///   extension package, bringing both `index.ts` and unprefixed `.mcp.json`);
/// - for omp bare turns: `<config>/extension/omp-pkg/index.ts` (the door extension alone,
///   no MCP);
/// - for pi turns: `<config>/extension/pi-loader.ts` (the door extension, which registers
///   MCP unless `--steery-bare` is set).
pub(crate) fn launch_extension(harness: Harness, config: &Path, bare: bool) -> PathBuf {
    match (harness, bare) {
        (Harness::Omp, false) => config.join("extension/omp-pkg"),
        (Harness::Omp, true) => config.join("extension/omp-pkg/index.ts"),
        (Harness::Pi, _) => config.join("extension/pi-loader.ts"),
    }
}

/// The plan for this machine, under the protocol `picked`. Whether the release found is one
/// Steery speaks to is the runtime's to say, from `initialize`'s minimum.
pub async fn plan(
    harness: Harness,
    home: &Path,
    config: &Path,
    setup: Setup,
    picked: u32,
) -> Result<Planned, Error> {
    let refused = |why: String| Planned {
        found: None,
        refused: Some(why),
        entries: Vec::new(),
        notes: Vec::new(),
        install: None,
        needs: Vec::new(),
    };
    let root = match harness.root(home) {
        Ok(root) => root,
        Err(why) => return Ok(refused(why)),
    };
    let Some(binary) = harness.binary() else {
        // Where the harness's installer cannot run here, say why: the runtime shows it where
        // a person names the harness, and offers nothing.
        let (install, refused) = match harness.install().await {
            Ok(install) => (Some(install), None),
            Err(why) => (None, Some(why)),
        };
        return Ok(Planned {
            found: None,
            refused,
            entries: Vec::new(),
            notes: vec![
                "Not installed here. The driver found no executable. A configuration directory \
                 does not prove that an executable is installed."
                    .into(),
            ],
            install,
            needs: Vec::new(),
        });
    };
    // omp and pi read the same variable for their folder, and one folder holds one plugin
    // loader: where both are installed there, neither is set up.
    let other = harness.other();
    if other.binary().is_some() && other.root(home).as_ref() == Ok(&root) {
        return Ok(refused(format!(
            "pi and omp are both installed here, and both keep their configuration in {}. Steery \
             writes its plugin's loader there as one file, and that file cannot belong to both. \
             Unset the variable that moved them together, or give each one its own directory. \
             Then run setup again.",
            root.display()
        )));
    }
    let release = version(&binary).await.as_deref().and_then(release_within);
    let mut notes = Vec::new();
    if release.is_none() {
        notes.push(
            "`--version` did not answer, so the driver says nothing about this build.".into(),
        );
    }
    notes.extend(harness.others_note(&binary));
    let found = Found {
        binary,
        release: release
            .map(|(major, minor, patch)| format!("{major}.{minor}.{patch}"))
            .unwrap_or_default(),
        root: root.clone(),
    };
    let named = config.join("extension").join(harness.id());
    let skill = config
        .join("extension")
        .join(format!("{}-SKILL.md", harness.id()));
    let extension = extension(harness, &setup, &skill, picked)?;
    let mut digest = Sha256::new();
    for (name, text) in &extension {
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(text.as_bytes());
        digest.update([0]);
    }
    let digest: String = digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    let copy = config
        .join("extension")
        .join(format!("{}-{}", harness.id(), &digest[..16]));
    let loader = LOADER.replace("__STEERY_CURRENT__", literal(&named)?);
    let external = steery_driver_common::program::should_track_external(picked, setup.track_external);
    let omp_mcp = json!({ "type": "http", "url": setup.mcp_url, "timeout": 0 });
    let mut entries = Vec::new();
    entries.extend([
        Entry {
            path: skill,
            format: Format::Text,
            at: None,
            value: json!(setup.skill),
            carries: vec![Part::Skill],
        },
        Entry {
            path: named.clone(),
            format: Format::Text,
            at: None,
            value: json!(format!("{}\n", literal(&copy.join("index.ts"))?)),
            carries: vec![Part::Plugin],
        },
    ]);
    entries.extend(extension.into_iter().map(|(name, text)| Entry {
        path: copy.join(name),
        format: Format::Text,
        at: None,
        value: json!(text),
        carries: match (harness, name == CONFIG) {
            (Harness::Pi, true) => vec![Part::Plugin, Part::Mcp],
            _ => vec![Part::Plugin],
        },
    }));
    match harness {
        Harness::Omp => {
            entries.push(Entry {
                path: config.join("extension/omp-pkg/index.ts"),
                format: Format::Text,
                at: None,
                value: json!(loader),
                carries: vec![Part::Plugin],
            });
            entries.push(Entry {
                path: config.join("extension/omp-pkg/.mcp.json"),
                format: Format::Json,
                at: None,
                value: json!({ "mcpServers": { SERVER: omp_mcp } }),
                carries: vec![Part::Mcp],
            });
        }
        Harness::Pi => {
            entries.push(Entry {
                path: config.join("extension/pi-loader.ts"),
                format: Format::Text,
                at: None,
                value: json!(loader),
                carries: vec![Part::Plugin],
            });
        }
    }
    if external {
        if harness == Harness::Omp {
            // omp documents `timeout: 0` as turning its client's MCP timeout off; a process-wide
            // `OMP_MCP_TIMEOUT_MS` still takes precedence, and Steery sets that for nobody.
            entries.push(Entry {
                path: root.join("mcp.json"),
                format: Format::Json,
                at: Some(format!("/mcpServers/{SERVER}")),
                value: omp_mcp,
                carries: vec![Part::Mcp],
            });
        }
        entries.push(Entry {
            path: root.join("extensions/steery.ts"),
            format: Format::Text,
            at: None,
            value: json!(loader),
            carries: vec![Part::Plugin],
        });
    }
    notes.push(format!(
        "It gets {} {} itself decides when to ask and when to ask for the next instruction. \
         Nothing that Steery writes overrides that decision.",
        match harness {
            Harness::Omp => "the MCP entry, the skill and Steery's extension.",
            Harness::Pi => "the skill and Steery's extension. The extension holds its MCP entry.",
        },
        harness.id()
    ));
    notes.push(
        "Steery's extension says what each of its conversations does, and it puts your words \
         into an open conversation. If something in the extension fails, the harness works as \
         it does without Steery."
            .into(),
    );
    if harness == Harness::Pi {
        notes.extend(own_servers(&root).into_iter().map(|file| {
            format!(
                "{} has its own `{SERVER}` server. Remove it to use Steery's extension.",
                file.display()
            )
        }));
        notes.extend(mcp_off(&root).into_iter().map(|file| {
            format!(
                "{} turns off pi's built-in MCP support (`-builtin:mcp`). pi then connects no \
                 server that an extension registers, so pi's conversations get no Steery tools. \
                 Turn `builtin:mcp` on in `pi config`, and remove any other extension that \
                 registers `/mcp`.",
                file.display()
            )
        }));
    }
    Ok(Planned {
        found: Some(found),
        refused: None,
        entries,
        notes,
        install: None,
        needs: Vec::new(),
    })
}

/// Steery's MCP entry as pi's plugin registers it. pi bounds one request at `timeout`
/// seconds, 60 unless the entry says otherwise, and refuses anything but a positive
/// number. Its default exposure, `codemode`, declares a server's tools to the model only
/// inside scripts and keeps the server's instructions out of every prompt; `direct`
/// declares them as tools, the way every other harness holds them.
fn pi_entry(setup: &Setup) -> Value {
    json!({
        "url": setup.mcp_url,
        "type": "http",
        "timeout": setup.timeout,
        "exposure": "direct",
    })
}

/// Steery's extension for the harness, its placeholders filled: the harness; the door's
/// address; the MCP entry the extension registers, none in omp, which reads Steery's
/// from its own `mcp.json`; the skill's file, which goes into every turn's system prompt;
/// and whether the protocol `picked` has Steery's words fitted to the harness (17), which
/// shapes the turn's end the plugin says.
fn extension(
    harness: Harness,
    setup: &Setup,
    skill: &Path,
    picked: u32,
) -> Result<Vec<(&'static str, String)>, Error> {
    let door = setup.door.as_str();
    if door.is_empty() || door.contains(['"', '\\', '\n', '\r']) {
        return Err(Error::invalid(format!(
            "this door cannot be written into a string literal: {door}"
        )));
    }
    let mcp = match harness {
        Harness::Omp => "{}".to_owned(),
        Harness::Pi => pi_entry(setup).to_string(),
    };
    // Written into a "…" literal: the JSON's own quotes and escapes are escaped once more.
    let mcp = mcp.replace('\\', "\\\\").replace('"', "\\\"");
    let words = match steery_driver_common::program::words(picked) {
        true => "yes",
        false => "no",
    };
    let skill = literal(skill)?;
    Ok(EXTENSION
        .iter()
        .map(|&(name, text)| match name == CONFIG {
            true => (
                name,
                text.replace("__STEERY_HARNESS__", harness.id())
                    .replace("__STEERY_DOOR__", door)
                    .replace("__STEERY_MCP__", &mcp)
                    .replace("__STEERY_SKILL__", skill)
                    .replace("__STEERY_WORDS__", words),
            ),
            false => (name, text.to_owned()),
        })
        .collect())
}

/// The files named `name` that pi reads: pi's own, and each trusted project's under `.pi`.
fn pi_files(root: &Path, name: &str) -> Vec<PathBuf> {
    let mut files = vec![root.join(name)];
    if let Some(Value::Object(decisions)) = mcp::json(&root.join("trust.json")) {
        files.extend(
            decisions
                .iter()
                .filter(|(folder, trusted)| {
                    trusted.as_bool() == Some(true) && Path::new(folder).is_absolute()
                })
                .map(|(folder, _)| Path::new(folder).join(".pi").join(name)),
        );
    }
    files
}

/// The `mcp.json` files pi reads that hold a `steery` server of a person's own, which
/// would stand beside the one the plugin registers. pi reads `-` and `_` in a server's
/// name alike.
fn own_servers(root: &Path) -> Vec<PathBuf> {
    pi_files(root, "mcp.json")
        .into_iter()
        .filter(|file| {
            mcp::json(file).is_some_and(|config| {
                mcp::entries(&config).any(|(name, _)| name.replace('-', "_") == SERVER)
            })
        })
        .collect()
}

/// The `settings.json` files pi reads that turn off its built-in MCP support. Without that
/// support, pi connects no server an extension registers: Steery's tools never load.
fn mcp_off(root: &Path) -> Vec<PathBuf> {
    pi_files(root, "settings.json")
        .into_iter()
        .filter(|file| {
            mcp::json(file).is_some_and(|settings| {
                settings
                    .get("extensions")
                    .and_then(Value::as_array)
                    .is_some_and(|list| list.iter().any(|one| one.as_str() == Some("-builtin:mcp")))
            })
        })
        .collect()
}

/// A path as it goes into a string literal of the plugin.
fn literal(path: &Path) -> Result<&str, Error> {
    path.to_str()
        .filter(|path| !path.contains(['"', '\\', '\n', '\r']))
        .ok_or_else(|| {
            Error::invalid(format!(
                "this path cannot be named in the plugin: {}",
                path.display()
            ))
        })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The variables omp and pi read for their folders, and `PATH`, are the process's: one
    /// test at a time changes them, or runs what they find.
    pub(crate) static ENVIRONMENT: std::sync::Mutex<()> = std::sync::Mutex::new(());

    const MOVED: [&str; 4] = [
        "PI_CODING_AGENT_DIR",
        "PI_CONFIG_DIR",
        "OMP_PROFILE",
        "PI_PROFILE",
    ];

    fn given() -> Setup {
        Setup {
            mcp_url: "http://127.0.0.1:7777/mcp".into(),
            skill: "---\nname: steery\n---\n".into(),
            hook: "/usr/local/bin/steery hook omp".into(),
            door: "ws://127.0.0.1:7777/door".into(),
            release: "1.0.0".into(),
            timeout: 120,
            trusts: Vec::new(),
            ask: Vec::new(),
            track_external: false,
        }
    }

    #[test]
    fn each_harness_has_one_root_and_never_an_invented_one() {
        let _held = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let home = Path::new("/home/person");
        for name in MOVED {
            // SAFETY: the environment is changed only under `ENVIRONMENT`.
            unsafe { std::env::remove_var(name) };
        }
        for harness in [Harness::Omp, Harness::Pi] {
            assert_eq!(
                harness.root(home).unwrap(),
                harness.default_root(home),
                "{}",
                harness.id()
            );
        }
        // omp forked from pi and took its own folder: one harness's conversations are never
        // read or configured as the other's.
        assert_eq!(Harness::Pi.root(home).unwrap(), home.join(".pi/agent"));
        assert_eq!(Harness::Omp.root(home).unwrap(), home.join(".omp/agent"));
        // SAFETY: as above.
        unsafe { std::env::set_var("OMP_PROFILE", "work") };
        assert_eq!(
            Harness::Omp.root(home).unwrap(),
            home.join(".omp/profiles/work/agent")
        );
        unsafe { std::env::set_var("PI_CODING_AGENT_DIR", "relative/agent") };
        assert!(
            Harness::Omp.root(home).is_err(),
            "a relative folder is no root"
        );
        for name in MOVED {
            unsafe { std::env::remove_var(name) };
        }
    }

    /// pi and omp read the same variables, so a machine that moves one moves both, and the
    /// plugin's loader Steery writes is one file that cannot belong to two harnesses. Neither
    /// is set up on the guess that the folder is really the other's.
    #[test]
    fn two_harnesses_in_one_directory_are_both_refused() {
        let _held = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let dir = std::env::temp_dir().join(format!("pi-family-shared-{}", std::process::id()));
        let bin = dir.join("bin");
        let shared = dir.join("agent");
        std::fs::create_dir_all(&bin).unwrap();
        for harness in [Harness::Omp, Harness::Pi] {
            let fake = bin.join(harness.id());
            std::fs::write(&fake, "#!/bin/sh\necho 99.0.0\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        // SAFETY: the environment is changed only under `ENVIRONMENT`.
        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("PI_CODING_AGENT_DIR", &shared);
        }
        for harness in [Harness::Omp, Harness::Pi] {
            let planned = runtime
                .block_on(plan(
                    harness,
                    &dir,
                    &dir.join("config"),
                    given(),
                    steery_sdk::WORDS,
                ))
                .unwrap();
            let why = planned.refused.expect("refused with a reason");
            assert!(why.contains(&shared.display().to_string()), "{why}");
            assert!(planned.entries.is_empty(), "nothing is written for either");
        }
        // Only one installed: the folder is that one's alone. The skill stays out of its
        // skills folder, beside the plugin's copy that puts it into the prompt.
        std::fs::remove_file(bin.join("pi")).unwrap();
        let planned = runtime
            .block_on(plan(
                Harness::Omp,
                &dir,
                &dir.join("config"),
                given(),
                steery_sdk::WORDS,
            ))
            .unwrap();
        assert_eq!(planned.refused, None);
        let skill = planned
            .entries
            .iter()
            .find(|entry| entry.carries == [Part::Skill])
            .expect("the skill");
        assert_eq!(skill.path, dir.join("config/extension/omp-SKILL.md"));
        let config = planned
            .entries
            .iter()
            .find(|entry| {
                entry.path.file_name().is_some_and(|name| name == CONFIG)
                    && entry.path.starts_with(dir.join("config/extension"))
                    && entry
                        .path
                        .parent()
                        .and_then(|copy| copy.file_name())
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("omp-"))
            })
            .expect("the plugin's copy");
        let copy = config.path.parent().unwrap();
        let named = planned
            .entries
            .iter()
            .find(|entry| entry.path == dir.join("config/extension/omp"))
            .expect("the copy's name");
        assert_eq!(
            named.value.as_str().unwrap(),
            format!("{}\n", copy.join("index.ts").display())
        );
        assert!(
            planned
                .entries
                .iter()
                .any(|entry| entry.path == copy.join("index.ts"))
        );
        assert!(
            planned
                .entries
                .iter()
                .filter(|entry| entry.path.starts_with(copy))
                .all(|entry| !entry.value.as_str().unwrap().contains("__STEERY_")),
            "every placeholder is filled"
        );
        let source = config.value.as_str().unwrap();
        assert!(source.contains(&format!(
            "const SKILL: string = \"{}\";",
            skill.path.display()
        )));
        assert!(source.contains("const PICKED: string = \"yes\";"));
        // Protocol 20 with track_external=false writes zero files under the harness root.
        let isolated = runtime
            .block_on(plan(
                Harness::Omp,
                &dir,
                &dir.join("config"),
                given(),
                steery_sdk::TRACK_EXTERNAL,
            ))
            .unwrap();
        assert!(
            isolated
                .entries
                .iter()
                .all(|entry| entry.path.starts_with(dir.join("config"))),
            "no global harness entries when track_external is false"
        );
        assert!(
            isolated
                .entries
                .iter()
                .any(|entry| entry.path == dir.join("config/extension/omp-pkg/.mcp.json"))
        );
        assert!(
            isolated
                .entries
                .iter()
                .any(|entry| entry.path == dir.join("config/extension/omp-pkg/index.ts"))
        );
        // Protocol 20 with track_external=true writes global mcp.json and extensions/steery.ts.
        let tracked = runtime
            .block_on(plan(
                Harness::Omp,
                &dir,
                &dir.join("config"),
                Setup {
                    track_external: true,
                    ..given()
                },
                steery_sdk::TRACK_EXTERNAL,
            ))
            .unwrap();
        assert!(
            tracked
                .entries
                .iter()
                .any(|entry| entry.path == shared.join("mcp.json"))
        );
        assert!(
            tracked
                .entries
                .iter()
                .any(|entry| entry.path == shared.join("extensions/steery.ts"))
        );
        // pi alone, its built-in MCP support turned off: the plan says Steery's tools never load.
        std::fs::rename(bin.join("omp"), bin.join("pi")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            shared.join("settings.json"),
            r#"{"extensions": ["-builtin:mcp"]}"#,
        )
        .unwrap();
        let pi = runtime
            .block_on(plan(
                Harness::Pi,
                &dir,
                &dir.join("config"),
                given(),
                steery_sdk::WORDS,
            ))
            .unwrap();
        assert_eq!(pi.refused, None);
        let off = format!(
            "{} turns off pi's built-in MCP support",
            shared.join("settings.json").display()
        );
        assert!(
            pi.notes.iter().any(|note| note.starts_with(&off)),
            "{:?}",
            pi.notes
        );
        unsafe {
            std::env::set_var("PATH", path);
            std::env::remove_var("PI_CODING_AGENT_DIR");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// omp's installer writes `~/.local/bin/omp`, which a shell that has not read its
    /// profile since lacks on `PATH`: the plan finds it there, by its absolute path, and
    /// where it is not there either, offers omp's own installer.
    #[test]
    fn omp_in_its_installers_folder_off_path_is_found() {
        let _held = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let home = std::env::temp_dir().join(format!("pi-family-installed-{}", std::process::id()));
        let tools = home.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for tool in ["sh", "curl"] {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(tool))
                .find(|candidate| candidate.exists())
                .expect("sh and curl on this machine");
            std::os::unix::fs::symlink(real, tools.join(tool)).unwrap();
        }
        let (path, home_was) = (std::env::var_os("PATH"), std::env::var_os("HOME"));
        // SAFETY: the environment is changed only under `ENVIRONMENT`.
        unsafe {
            std::env::set_var("PATH", &tools);
            std::env::set_var("HOME", &home);
            std::env::remove_var("PI_INSTALL_DIR");
        }
        let missing = runtime
            .block_on(plan(
                Harness::Omp,
                &home,
                &home.join("config"),
                given(),
                steery_sdk::WORDS,
            ))
            .unwrap();
        assert!(missing.found.is_none());
        let install = missing.install.expect("omp's installer is offered");
        assert_eq!(install.argv[..2], ["sh".to_owned(), "-c".to_owned()]);
        assert!(
            install.about.contains(&install.argv[2]),
            "{}",
            install.about
        );
        let omp = home.join(".local/bin/omp");
        std::fs::create_dir_all(omp.parent().unwrap()).unwrap();
        std::fs::write(&omp, "#!/bin/sh\necho 99.0.0\n").unwrap();
        std::fs::set_permissions(&omp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = runtime
            .block_on(plan(
                Harness::Omp,
                &home,
                &home.join("config"),
                given(),
                steery_sdk::WORDS,
            ))
            .unwrap();
        assert_eq!(found.found.map(|found| found.binary), Some(omp));
        assert_eq!(found.install, None);
        unsafe {
            for (name, was) in [("PATH", path), ("HOME", home_was)] {
                match was {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// pi's installer is offered only where `node` names a release new enough; one whose
    /// `--version` hangs (a broken shim, a version manager waiting on input) is given up
    /// on after the probe's time and killed, and never holds the driver meanwhile.
    #[test]
    fn pi_is_offered_only_where_node_answers_new_enough() {
        let _held = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let home = std::env::temp_dir().join(format!("pi-family-node-{}", std::process::id()));
        let tools = home.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        use std::os::unix::fs::PermissionsExt;
        for tool in ["sh", "curl"] {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|dir| Path::new(dir).join(tool))
                .find(|candidate| candidate.exists())
                .expect("sh and curl on this machine");
            std::os::unix::fs::symlink(real, tools.join(tool)).unwrap();
        }
        // Written whole before it is in place, so none is run half written.
        let script = |name: &str, body: &str| {
            let written = tools.join(format!("{name}.tmp"));
            std::fs::write(&written, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::rename(&written, tools.join(name)).unwrap();
        };
        script("npm", "exit 0");
        let (path, home_was) = (std::env::var_os("PATH"), std::env::var_os("HOME"));
        // SAFETY: the environment is changed only under `ENVIRONMENT`.
        unsafe {
            std::env::set_var("PATH", &tools);
            std::env::set_var("HOME", &home);
        }
        let offered = || {
            runtime
                .block_on(plan(
                    Harness::Pi,
                    &home,
                    &home.join("config"),
                    given(),
                    steery_sdk::WORDS,
                ))
                .unwrap()
                .install
                .is_some()
        };
        script("node", "echo v22.19.0");
        assert!(offered(), "new enough");
        script("node", "echo v20.11.1");
        assert!(!offered(), "too old");
        let sleep = ["/usr/bin/sleep", "/bin/sleep"]
            .into_iter()
            .find(|sleep| Path::new(sleep).exists())
            .expect("sleep on this machine");
        script("node", &format!("exec {sleep} 60"));
        let began = std::time::Instant::now();
        let (planned, ticked) = runtime.block_on(async {
            let ticked = async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                std::time::Instant::now()
            };
            let planned = async {
                let planned = plan(
                    Harness::Pi,
                    &home,
                    &home.join("config"),
                    given(),
                    steery_sdk::WORDS,
                )
                .await;
                (planned, std::time::Instant::now())
            };
            let ((planned, at), ticked) = tokio::join!(planned, ticked);
            (planned.map(|planned| (planned, at)), ticked)
        });
        let (planned, at) = planned.unwrap();
        assert_eq!(planned.install, None, "a node that hangs names no release");
        assert!(ticked < at, "the driver went on meanwhile");
        let took = began.elapsed();
        assert!(
            took < steery_driver_common::program::PROBE + std::time::Duration::from_secs(3),
            "{took:?}"
        );
        unsafe {
            for (name, was) in [("PATH", path), ("HOME", home_was)] {
                match was {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
        }
        std::fs::remove_dir_all(&home).unwrap();
    }
}
