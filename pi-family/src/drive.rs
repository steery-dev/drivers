//! The harness's own way in, from its command line.
//!
//! Both harnesses run kept: `omp --mode rpc --no-ui` and `pi --mode rpc` stay up between
//! turns with a standard input that never ends (`Stdin::Held`), and take every turn's
//! words, the first included, through Steery's plugin door; their standard output is never
//! read. omp continues a conversation by id, `--resume <id>`, and forks one with `--fork
//! <id>`; pi by its transcript, `--session <file>` and `--fork <file>`. A fork starts in the
//! folder the turn starts in. A conversation whose folder is gone neither resumes, and says
//! so. Neither makes a worktree for a turn, so a fork or a new conversation asked for in one
//! starts in one this driver makes where omp makes its own ([`worktree`]).
//!
//! Either harness's standard error says what it refuses to start, before its door opens.
//! omp's `--model` resolves loosely, so a pick goes to omp only as one of its own catalog's
//! entries; pi's goes to Steery's plugin too (`--steery-model`), which ends the process with
//! a refusal where pi does not run exactly that pick.
//!
//! A bare turn (`start`'s `bare`) runs on its system prompt alone, with the shell as its
//! only tool and Steery's plugin as its only extension ([`bared`]), whatever its act.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use steery_driver_common::receipt::{self, marked};
use steery_sdk::wire::harness::{
    Act, BareTools, Execution, Held, HeldBy, Holder, Launch, Look, Looked, Marked, ReadAs, Reader,
    ReaderFile, ReaderPlan, ReaderTools, Receipt, ReceiptFind, ReceiptMark, Sample, Sampled, Start,
    Stdin, Stream, Terminal, TerminalCommand, TurnLine, TurnRead,
};
use steery_sdk::{Error, refusal};

use crate::Harness;
use crate::models::{Catalog, PI_SETTINGS};
use crate::transcripts::{self, Store};

/// The file a reader is asked through, in its private folder.
const ASKED: &str = "asked.txt";

/// `held`: neither harness keeps a registry of its own, so the runtime looks for a process
/// holding the transcript open or naming it, and asks the plugin door. Every omp process
/// holds its conversation's transcript open. A pi without Steery's plugin holds nothing
/// open and renames its process `pi`, so a pi no door, turn or `STEERY_STARTED` answers
/// for may hold any conversation: a stray.
pub fn held(store: &Store, held: Held) -> HeldBy {
    HeldBy::Look(Looked {
        look: Look {
            transcripts: store.transcripts(&held.external_id),
            strays: store.harness() == Harness::Pi,
            beyond: Vec::new(),
        },
    })
}

/// `idle`: the harness writes nothing that says a conversation is running but its plugin
/// door, and the runtime reads the door itself. Without one, a conversation on disk is
/// idle exactly where no process holds it (and, in pi, no stray runs).
pub fn idle(store: &Store, held: Held) -> Sampled {
    let observed_at = steery_driver_common::time::now_ms();
    Sampled {
        sample: (!store.transcripts(&held.external_id).is_empty()).then_some(Sample {
            state: Execution::Finished,
            observed_at,
            started_at: None,
            ended_at: None,
            model: None,
            thinking: None,
            error: None,
            account: None,
            vendor_model: None,
            vacant: true,
            if_unheld: true,
        }),
    }
}

/// Steery's plugin's own flags in pi, which pick exactly or refuse.
const STEERY_MODEL: &str = "steery-model";
const STEERY_THINKING: &str = "steery-thinking";

/// `start`: the launch plan of a turn: the harness kept with its standard input held, its
/// words to come through its door.
pub async fn start(
    home: &Path,
    config: &Path,
    store: &Store,
    catalog: &Catalog,
    start: Start,
) -> Result<Launch, Error> {
    let harness = store.harness();
    let binary = harness.need_binary()?;
    // Workspace conversations resolve by id inside the mounted account (with `--session-rel`
    // letting `exec_launch` pick the exact winning transcript inside `PI_CODING_AGENT_DIR`).
    // An existing local transcript stays at its original path across the move.
    let mut session_rel: Option<String> = None;
    let mut session_file: Option<PathBuf> = None;
    let mut named = |id: &str, file: PathBuf| match harness {
        Harness::Omp if !file.starts_with(store.root()) => {
            session_rel = workspace_session_rel(&file);
            session_file = Some(file);
            Ok(id.to_owned())
        }
        _ => file
            .into_os_string()
            .into_string()
            .map_err(|_| Error::invalid("the transcript's path is not UTF-8")),
    };
    let opened = match (start.act, start.external_id.as_deref()) {
        (Act::Continue, Some(id)) => {
            let file = store.find(id)?;
            if let Some(cwd) = transcripts::head(&file).cwd
                && !cwd.is_dir()
            {
                return Err(Error::refused(
                    steery_sdk::refusal::Word::NoPlace,
                    format!(
                        "{} is gone, and {} can resume the conversation only there",
                        cwd.display(),
                        harness.id()
                    ),
                ));
            }
            let flag = match harness {
                Harness::Omp => "--resume",
                Harness::Pi => "--session",
            };
            Some([flag.into(), named(id, file)?])
        }
        (Act::Fork, Some(id)) => {
            let file = store.find(id)?;
            Some(["--fork".into(), named(id, file)?])
        }
        (Act::Continue | Act::Fork, None) => {
            return Err(Error::invalid(
                "a continue or a fork must name its conversation",
            ));
        }
        (Act::New, _) => None,
        (Act::Hand, _) => {
            return Err(Error::refused(
                steery_sdk::refusal::Word::SelectionUnsupported,
                format!("{} does not take a handed-over conversation", harness.id()),
            ));
        }
    };
    let mut resolved_model: Option<String> = None;
    let mut requested_model: Option<String> = None;
    let mut resolve_model = false;
    if let Some(model) = &start.model {
        // Always forward the originally requested model so `exec_launch` can re-resolve
        // against a mounted bundle `PI_CODING_AGENT_DIR` even when the host catalog exact-matches.
        requested_model = Some(model.clone());
        match catalog.resolve(harness, store.root(), model).await {
            Ok(Some(resolved)) => {
                resolved_model = Some(resolved);
            }
            Ok(None) | Err(_) => {
                // Host store.root() did not resolve `model` (empty ~/.omp/agent or ~/.pi/agent
                // on a pool machine, host catalog probe error, or an omp model that needs
                // synthesis). Defer final resolution, synthesis, and ModelMissing refusal to
                // `exec_launch` after runtime bundle overlays mount `PI_CODING_AGENT_DIR`.
                resolve_model = true;
                resolved_model = Some(model.clone());
            }
        }
    }
    // Made once nothing is left to refuse, so a turn refused leaves no worktree behind.
    let cwd = match start.worktree && start.act != Act::Continue {
        true => worktree(harness, home, &start.cwd)
            .await
            .map_err(|why| Error::refused(steery_sdk::refusal::Word::StartFailed, why))?
            .unwrap_or(start.cwd),
        false => start.cwd,
    };
    let extra = match &start.bare {
        Some(bare) => bared(harness, config, &start.folder, &bare.system, bare.tools)
            .map_err(|why| Error::refused(steery_sdk::refusal::Word::StartFailed, why))?,
        None => match harness {
            Harness::Omp => omp_flags(config, &start.folder, None),
            Harness::Pi => pi_flags(config),
        }
        .map_err(|why| Error::refused(steery_sdk::refusal::Word::StartFailed, why))?,
    };
    let mut inner_argv: Vec<String> = vec![binary.to_string_lossy().into_owned()];
    inner_argv.extend(args(
        harness,
        opened,
        resolved_model.as_deref().or(start.model.as_deref()),
        start.thinking.as_deref(),
        extra,
    ));
    // Every pi-family turn (omp and pi, normal and bare) execs through the launch wrapper so
    // per-turn agent dir isolation, omp model synthesis, omp-pkg MCP materialization, and clean
    // HOME projection all read the active PI_CODING_AGENT_DIR AFTER runtime bundle overlays apply.
    let me = std::env::current_exe().map_err(|e| {
        Error::refused(
            steery_sdk::refusal::Word::StartFailed,
            format!("cannot find this driver: {e}"),
        )
    })?;
    let to_utf8 = |p: PathBuf| {
        p.into_os_string().into_string().map_err(|path| {
            Error::refused(
                steery_sdk::refusal::Word::StartFailed,
                format!("{} is not UTF-8", PathBuf::from(path).display()),
            )
        })
    };
    let mut argv = vec![
        to_utf8(me)?,
        LAUNCH_MODE.to_owned(),
        "--turn-dir".to_owned(),
        to_utf8(start.folder.clone())?,
    ];
    if harness == Harness::Omp && start.bare.is_none() {
        argv.extend([
            "--omp-pkg".to_owned(),
            to_utf8(start.folder.join("omp-pkg"))?,
            "--index".to_owned(),
            to_utf8(crate::setup::launch_extension(Harness::Omp, config, true))?,
            "--fallback-mcp".to_owned(),
            to_utf8(crate::setup::launch_extension(Harness::Omp, config, false).join(".mcp.json"))?,
        ]);
        if start.act == Act::Continue
            && let Some(id) = start.external_id.as_deref()
        {
            argv.extend(["--session-id".to_owned(), id.to_owned()]);
        }
    }
    if let Some(rel) = session_rel {
        argv.extend(["--session-rel".to_owned(), rel]);
    }
    if let Some(file) = session_file {
        argv.extend(["--session-file".to_owned(), to_utf8(file)?]);
    }
    if let Some(model) = requested_model {
        argv.extend(["--requested-model".to_owned(), model]);
    }
    if resolve_model {
        argv.push("--resolve-model".to_owned());
    }
    argv.push("--".to_owned());
    argv.extend(inner_argv);
    Ok(Launch {
        argv,
        env: BTreeMap::new(),
        cwd,
        stdin: Stdin::Held,
        inbox: false,
    })
}

/// Workspace config markers searched on directories strictly between `home` and a git
/// repository's root. When any ancestor carries one, placing worktrees under
/// `<parent>/.steery-wt/` preserves native upward discovery of org extensions, skills,
/// MCP configs, and context files (for both `pi` and `omp`) without dirtying git.
const ANCESTOR_MARKERS: &[&str] = &[
    ".pi",
    ".omp",
    ".agents",
    ".claude",
    ".mcp.json",
    "AGENTS.md",
    "CLAUDE.md",
];

/// Directory name used beside a repository when an ancestor carries workspace config.
const WORKTREE_DIR: &str = ".steery-wt";

/// Returns a sibling worktree root `<parent>/.steery-wt` when a proper ancestor between
/// `home` and `top` (excluding `home` itself) holds workspace config and `parent` is not
/// itself inside another git repository. Reuses an existing `.steery-wt` when forking
/// from a worktree already placed there so slots never nest.
async fn ancestor_worktree_root(home: &Path, top: &Path) -> Option<PathBuf> {
    let parent = top.parent()?;
    let canon_home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let canon_parent = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    if !canon_parent.starts_with(&canon_home) || canon_parent == canon_home {
        return None;
    }
    let has_marker = canon_parent
        .ancestors()
        .take_while(|anc| *anc != canon_home.as_path())
        .any(|anc| {
            ANCESTOR_MARKERS
                .iter()
                .any(|marker| anc.join(marker).exists())
        });
    if !has_marker {
        return None;
    }
    // Reuse the existing `.steery-wt` when forking from inside a worktree already placed there.
    let target = match parent
        .parent()
        .filter(|grand| grand.file_name().is_some_and(|name| name == WORKTREE_DIR))
    {
        Some(existing) => existing.to_path_buf(),
        None => parent.join(WORKTREE_DIR),
    };
    let check_dir = target.parent().unwrap_or(parent);
    if git(check_dir, &["rev-parse", "--is-inside-work-tree"])
        .await
        .is_ok()
    {
        return None;
    }
    Some(target)
}

/// A new worktree of the repository `cwd` is in, detached at its `HEAD`, and the folder in
/// it that `cwd` is (the worktree itself where that folder holds nothing the repository
/// tracks); none where `cwd` is in no repository, which the turn then runs in itself. It is
/// made where omp keeps the worktrees it makes for its tasks and `omp worktree`: under
/// `OMP_WORKTREE_DIR` (absolute, or under `~/`), else `<parent>/.steery-wt` when an ancestor
/// workspace folder holds extensions/skills/context (preserving upward discovery), else
/// `<base>/wt` — `~/.omp/wt`, and for pi, which makes none, `~/.pi/wt` — as
/// `<4 hex>/<repository>`.
async fn worktree(harness: Harness, home: &Path, cwd: &Path) -> Result<Option<PathBuf>, String> {
    let Ok(top) = git(cwd, &["rev-parse", "--show-toplevel"]).await else {
        return Ok(None);
    };
    let top = PathBuf::from(top);
    let set = match harness {
        Harness::Omp => std::env::var("OMP_WORKTREE_DIR").ok(),
        Harness::Pi => None,
    };
    let root = match set.as_deref().map(str::trim) {
        Some(dir) if Path::new(dir).is_absolute() => PathBuf::from(dir),
        Some(dir) if dir.starts_with("~/") => home.join(&dir[2..]),
        _ => match ancestor_worktree_root(home, &top).await {
            Some(inherited) => inherited,
            None => harness.base(home)?.join("wt"),
        },
    };
    let name = top.file_name().ok_or("the repository has no name")?;
    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.subsec_nanos())
        ^ std::process::id();
    let dir = (0..=u16::MAX)
        .map(|n| {
            let slot = (seed as u16).wrapping_add(n);
            root.join(format!("{slot:04x}")).join(name)
        })
        .find(|dir| !dir.exists())
        .ok_or_else(|| format!("every slot under {} is taken", root.display()))?;
    let dir_arg = dir.to_str().ok_or("the worktree's path is not UTF-8")?;
    git(&top, &["worktree", "add", "--detach", dir_arg, "HEAD"])
        .await
        .map_err(|why| format!("cannot make a worktree at {dir_arg}: {why}"))?;
    let within = cwd
        .canonicalize()
        .ok()
        .and_then(|cwd| {
            let top = top.canonicalize().ok()?;
            cwd.strip_prefix(top).ok().map(Path::to_path_buf)
        })
        .unwrap_or_default();
    let inside = dir.join(within);
    Ok(Some(if inside.is_dir() { inside } else { dir }))
}

/// What `git` said on standard output where it succeeded, else on standard error.
async fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = steery_sdk::start::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(steery_sdk::start::Stdio::null())
        .kill_on_drop(true)
        .output_async()
        .await
        .map_err(|e| format!("cannot run git: {e}"))?;
    let said = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_owned();
    match out.status.success() {
        true => Ok(said(&out.stdout)),
        false => Err(said(&out.stderr)),
    }
}

/// Subcommand used by `steery-driver-omp` and `steery-driver-pi` to apply per-turn isolation
/// against the live environment (after runtime workspace and bundle overlays set
/// `PI_CODING_AGENT_DIR` and `STEERY_ISOLATED_MCP_CONFIG`) before `exec`ing the harness with
/// the same PID, PPID (`STEERY_STARTED`), and held stdin.
pub const LAUNCH_MODE: &str = "launch";

#[derive(Default)]
struct LaunchSpec {
    turn_dir: Option<PathBuf>,
    omp_pkg: Option<PathBuf>,
    index: Option<PathBuf>,
    fallback_mcp: Option<PathBuf>,
    session_id: Option<String>,
    session_rel: Option<String>,
    session_file: Option<PathBuf>,
    requested_model: Option<String>,
    resolve_model: bool,
}

struct PreparedLaunch {
    agent_dir: Option<PathBuf>,
    home: Option<PathBuf>,
    scrub_env: bool,
}

/// Create or reset an empty, private working directory (`<turn_dir>/probe`) for
/// `resolve_live_model` so probing harnesses never runs in an untrusted repository cwd.
fn prepare_probe_cwd(turn_dir: &Path) -> Result<PathBuf, String> {
    let probe = turn_dir.join("probe");
    if probe.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(&probe)
            .or_else(|_| std::fs::remove_file(&probe))
            .map_err(|e| format!("cannot reset {}: {e}", probe.display()))?;
    }
    steery_driver_common::fs::create_dir_0700(&probe)
        .map_err(|e| format!("cannot create {}: {e}", probe.display()))?;
    Ok(probe)
}

#[derive(Debug)]
struct LaunchFailure {
    word: &'static str,
    why: String,
}

/// Whether a bundled turn should prefer live model resolution over a cross-provider
/// `find_defined_model` hit because the request explicitly names an authenticated built-in
/// provider in `root`.
fn prefer_live_for_defined(
    harness: Harness,
    root: &Path,
    requested: &str,
    defined: Option<&str>,
    bundled: bool,
    allow_env_auth: bool,
) -> bool {
    bundled
        && defined.is_some_and(|hit| {
            let (req_provider, _) = steery_sdk::model_match::split_provider(requested);
            let (hit_provider, _) = steery_sdk::model_match::split_provider(hit);
            req_provider.is_some_and(|rp| {
                hit_provider.is_none_or(|hp| !hp.eq_ignore_ascii_case(rp))
                    && crate::models::has_authenticated_provider(harness, root, rp, allow_env_auth)
            })
        })
}

async fn prepare_launch(
    harness: Harness,
    binary: &Path,
    spec: &LaunchSpec,
    env_agent_dir: Option<&Path>,
    home: Option<&Path>,
    isolated_mcp_path: Option<&Path>,
    rest: &mut [String],
) -> Result<PreparedLaunch, LaunchFailure> {
    let fail_start = |why: String| LaunchFailure {
        word: refusal::START_FAILED,
        why,
    };
    let turn_dir = spec
        .turn_dir
        .clone()
        .or_else(|| {
            spec.omp_pkg
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        })
        .ok_or_else(|| fail_start("launch requires --turn-dir".into()))?;

    let active_root = || -> Result<PathBuf, LaunchFailure> {
        if let Some(dir) = env_agent_dir {
            return Ok(dir.to_path_buf());
        }
        let home = home.ok_or_else(|| fail_start("HOME is not set".into()))?;
        harness.root(home).map_err(fail_start)
    };

    let should_resolve = spec.resolve_model || env_agent_dir.is_some();
    let allow_env_auth = env_agent_dir.is_none();
    let mut override_agent_dir: Option<PathBuf> = None;
    let projected_home = match harness {
        Harness::Omp => {
            if let Some(omp_pkg) = spec.omp_pkg.as_deref() {
                let (Some(index), Some(fallback_mcp)) =
                    (spec.index.as_deref(), spec.fallback_mcp.as_deref())
                else {
                    return Err(fail_start(
                        "omp launch with --omp-pkg requires --index and --fallback-mcp".into(),
                    ));
                };
                prepare_omp_pkg(
                    omp_pkg,
                    index,
                    fallback_mcp,
                    isolated_mcp_path,
                    spec.session_id.as_deref(),
                )
                .map_err(fail_start)?;
            }
            resolve_overlay_session_arg(
                rest,
                spec.session_rel.as_deref(),
                spec.session_file.as_deref(),
                env_agent_dir,
            );
            let projected = match home {
                Some(home) => steery_driver_common::isolation::project_home_always_without_agents(
                    home,
                    &turn_dir.join("home"),
                )
                .map_err(fail_start)?,
                None => None,
            };
            if let Some(requested) = spec.requested_model.as_deref()
                && should_resolve
            {
                let root = active_root()?;
                let defined = crate::models::find_defined_model(
                    Harness::Omp,
                    &root,
                    requested,
                    allow_env_auth,
                );
                let prefer_live = prefer_live_for_defined(
                    Harness::Omp,
                    &root,
                    requested,
                    defined.as_deref(),
                    env_agent_dir.is_some(),
                    allow_env_auth,
                );
                let chosen = if let Some(hit) = defined.as_deref()
                    && !prefer_live
                {
                    Some(hit.to_owned())
                } else if env_agent_dir.is_some() {
                    let probe_cwd = prepare_probe_cwd(&turn_dir).map_err(fail_start)?;
                    crate::models::resolve_live_model(
                        Harness::Omp,
                        binary,
                        &root,
                        projected.as_deref(),
                        &probe_cwd,
                        requested,
                    )
                    .await
                    .map_err(fail_start)?
                    .or(defined)
                } else {
                    defined
                };
                if let Some(resolved) = chosen {
                    set_model_arg(rest, &resolved);
                } else {
                    match crate::models::synthesize_isolated_omp_model(&root, &turn_dir, requested)
                        .map_err(fail_start)?
                    {
                        Some((agent_dir, synthesized)) => {
                            override_agent_dir = Some(agent_dir);
                            set_model_arg(rest, &synthesized);
                        }
                        None => {
                            return Err(LaunchFailure {
                                word: refusal::MODEL_MISSING,
                                why: format!("omp does not list the model {requested} here"),
                            });
                        }
                    }
                }
            }
            projected
        }
        Harness::Pi => {
            let root = active_root()?;
            let agent_dir = prepare_isolated_pi_agent_dir(&root, &turn_dir).map_err(fail_start)?;
            let projected = match home {
                Some(home) => steery_driver_common::isolation::project_home_without_agents(
                    home,
                    &turn_dir.join("home"),
                )
                .map_err(fail_start)?,
                None => None,
            };
            if let Some(requested) = spec.requested_model.as_deref()
                && should_resolve
            {
                let defined = crate::models::find_defined_model(
                    Harness::Pi,
                    &root,
                    requested,
                    allow_env_auth,
                );
                let prefer_live = prefer_live_for_defined(
                    Harness::Pi,
                    &root,
                    requested,
                    defined.as_deref(),
                    env_agent_dir.is_some(),
                    allow_env_auth,
                );
                let chosen = if let Some(hit) = defined.as_deref()
                    && !prefer_live
                {
                    Some(hit.to_owned())
                } else if env_agent_dir.is_some() {
                    let probe_cwd = prepare_probe_cwd(&turn_dir).map_err(fail_start)?;
                    crate::models::resolve_live_model(
                        Harness::Pi,
                        binary,
                        &agent_dir,
                        projected.as_deref(),
                        &probe_cwd,
                        requested,
                    )
                    .await
                    .map_err(fail_start)?
                    .or(defined)
                } else {
                    defined
                };
                match chosen {
                    Some(resolved) => {
                        set_model_arg(rest, &resolved);
                        set_steery_model_arg(rest, &resolved);
                    }
                    None => {
                        return Err(LaunchFailure {
                            word: refusal::MODEL_MISSING,
                            why: format!("pi does not list the model {requested} here"),
                        });
                    }
                }
            }
            override_agent_dir = Some(agent_dir);
            projected
        }
    };

    Ok(PreparedLaunch {
        agent_dir: override_agent_dir,
        home: projected_home,
        scrub_env: env_agent_dir.is_some(),
    })
}

/// Execute the shared `pi-family` turn wrapper: prepare `omp-pkg`, per-turn allowlisted
/// `PI_CODING_AGENT_DIR` isolation/model synthesis against the active `PI_CODING_AGENT_DIR`,
/// and clean `HOME` projection, then `exec` the harness in place.
pub async fn exec_launch(harness: Harness, mut args: impl Iterator<Item = String>) -> ! {
    let fail = |word: &str, why: String| -> ! {
        eprintln!("steery-refused: {}: {}", word, why.replace('\n', " "));
        std::process::exit(1);
    };
    let mut spec = LaunchSpec::default();
    let mut command: Vec<String> = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--turn-dir" => spec.turn_dir = Some(PathBuf::from(args.next().unwrap_or_default())),
            "--omp-pkg" => spec.omp_pkg = Some(PathBuf::from(args.next().unwrap_or_default())),
            "--index" => spec.index = Some(PathBuf::from(args.next().unwrap_or_default())),
            "--fallback-mcp" => {
                spec.fallback_mcp = Some(PathBuf::from(args.next().unwrap_or_default()))
            }
            "--session-id" => spec.session_id = Some(args.next().unwrap_or_default()),
            "--session-rel" => spec.session_rel = Some(args.next().unwrap_or_default()),
            "--session-file" => {
                spec.session_file = Some(PathBuf::from(args.next().unwrap_or_default()))
            }
            "--requested-model" => spec.requested_model = Some(args.next().unwrap_or_default()),
            "--resolve-model" => spec.resolve_model = true,
            "--" => {
                command.extend(args);
                break;
            }
            other => fail(
                refusal::START_FAILED,
                format!("unexpected launch argument {other}"),
            ),
        }
    }
    let Some((binary, rest)) = command.split_first_mut() else {
        fail(
            refusal::START_FAILED,
            "launch requires a command after --".into(),
        );
    };
    let isolated_env =
        std::env::var_os(steery_driver_common::mcp::ISOLATED_MCP_CONFIG_ENV).map(PathBuf::from);
    let env_agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let prepared = match prepare_launch(
        harness,
        Path::new(&*binary),
        &spec,
        env_agent_dir.as_deref(),
        home.as_deref(),
        isolated_env.as_deref(),
        rest,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(err) => fail(err.word, err.why),
    };
    let mut cmd = std::process::Command::new(&*binary);
    cmd.args(&*rest);
    if prepared.scrub_env {
        for var in crate::bundle_scrub_env() {
            cmd.env_remove(var);
        }
    }
    if let Some(agent_dir) = prepared.agent_dir {
        cmd.env("PI_CODING_AGENT_DIR", agent_dir);
    }
    if let Some(projected) = prepared.home {
        cmd.env("HOME", projected);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        fail(refusal::START_FAILED, format!("exec {binary}: {err}"));
    }
    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(err) => fail(refusal::START_FAILED, format!("spawn {binary}: {err}")),
        }
    }
}

fn set_model_arg(args: &mut [String], model: &str) {
    let mut i = 0;
    while i + 1 < args.len() {
        if args[i] == "--model" {
            args[i + 1] = model.to_owned();
            return;
        }
        i += 1;
    }
}

fn set_steery_model_arg(args: &mut [String], model: &str) {
    let prefix = format!("--{STEERY_MODEL}=");
    if let Some(arg) = args.iter_mut().find(|arg| arg.starts_with(&prefix)) {
        *arg = format!("{prefix}{model}");
    }
}

/// For a workspace `omp` transcript (`.../sessions/<folder>/<file>.jsonl`) outside the
/// host `store.root()`, return `<folder>/<file>.jsonl` so [`exec_launch`] can resolve
/// the exact winning file inside `PI_CODING_AGENT_DIR/sessions/` rather than letting
/// `omp --resume <id>` scan folders and open a stale duplicate.
fn workspace_session_rel(file: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    let folder = file.parent()?.file_name()?.to_str()?;
    let sessions = file.parent()?.parent()?.file_name()?.to_str()?;
    if sessions != "sessions" || folder.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{folder}/{name}"))
}

/// When `PI_CODING_AGENT_DIR` holds `sessions/<session_rel>`, rewrite `--resume <id>` or
/// `--fork <id>` in `args` to that exact file path so `omp` opens the winning transcript inside
/// the active overlay. If `PI_CODING_AGENT_DIR` is unset or does not mount that workspace's
/// `sessions/` directory, fall back to the durable canonical `session_file` discovered by the
/// driver so `omp --resume` never fails with `Session "<id>" not found`.
fn resolve_overlay_session_arg(
    args: &mut [String],
    session_rel: Option<&str>,
    session_file: Option<&Path>,
    agent_dir: Option<&Path>,
) {
    let resolved = session_rel
        .zip(agent_dir)
        .map(|(rel, dir)| dir.join("sessions").join(rel))
        .filter(|candidate| candidate.is_file())
        .or_else(|| session_file.filter(|f| f.is_file()).map(Path::to_path_buf));
    let Some(candidate) = resolved else {
        return;
    };
    let Some(path) = candidate.to_str() else {
        return;
    };
    let mut i = 0;
    while i + 1 < args.len() {
        if matches!(args[i].as_str(), "--resume" | "--fork") {
            args[i + 1] = path.to_owned();
            return;
        }
        i += 1;
    }
}

/// Build the per-turn `<folder>/omp-pkg/` directory with a symlinked `index.ts` and a
/// `.mcp.json` derived fail-closed from `STEERY_ISOLATED_MCP_CONFIG` (or materialized from
/// `fallback_mcp` with `Steery-Harness` and optional `Steery-External-Id` only when
/// `STEERY_ISOLATED_MCP_CONFIG` is unset).
fn prepare_omp_pkg(
    omp_pkg: &Path,
    index: &Path,
    fallback_mcp: &Path,
    isolated_mcp_path: Option<&Path>,
    session_id: Option<&str>,
) -> Result<(), String> {
    if !index.exists() {
        return Err(format!(
            "Steery's omp extension is missing at {}",
            index.display()
        ));
    }
    steery_driver_common::fs::create_dir_0700(omp_pkg)
        .map_err(|e| format!("cannot create {}: {e}", omp_pkg.display()))?;
    steery_driver_common::isolation::symlink_replace(index, &omp_pkg.join("index.ts"))?;
    let mcp_dest = omp_pkg.join(".mcp.json");
    match steery_driver_common::mcp::isolated_steery_mcp_from(isolated_mcp_path)? {
        Some(mut iso) => {
            steery_driver_common::mcp::merge_session_headers(&mut iso.headers, "omp", session_id);
            let mut entry = serde_json::Map::new();
            entry.insert("type".to_owned(), serde_json::json!("http"));
            entry.insert("url".to_owned(), serde_json::json!(iso.url));
            if !iso.headers.is_empty() {
                let headers: serde_json::Map<String, Value> = iso
                    .headers
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect();
                entry.insert("headers".to_owned(), Value::Object(headers));
            }
            let timeout_ms = iso
                .timeout
                .map(|secs| secs.saturating_mul(1_000))
                .unwrap_or(0);
            entry.insert("timeout".to_owned(), serde_json::json!(timeout_ms));
            let doc = serde_json::json!({
                "mcpServers": {
                    "steery": Value::Object(entry)
                }
            });
            let bytes = serde_json::to_vec_pretty(&doc)
                .map_err(|e| format!("cannot serialize {}: {e}", mcp_dest.display()))?;
            steery_driver_common::mcp::write_private_file(&mcp_dest, &bytes)?;
        }
        None => {
            let bytes = std::fs::read(fallback_mcp).map_err(|e| {
                format!(
                    "cannot read {} for {}: {e}",
                    fallback_mcp.display(),
                    mcp_dest.display()
                )
            })?;
            if let Ok(mut doc) = serde_json::from_slice::<Value>(&bytes)
                && let Some(entry) = doc
                    .pointer_mut("/mcpServers/steery")
                    .and_then(Value::as_object_mut)
            {
                steery_driver_common::mcp::apply_session_headers_object(
                    entry, "headers", "omp", session_id,
                );
                let out = serde_json::to_vec_pretty(&doc)
                    .map_err(|e| format!("cannot serialize {}: {e}", mcp_dest.display()))?;
                steery_driver_common::mcp::write_private_file(&mcp_dest, &out)?;
            } else {
                steery_driver_common::mcp::write_private_file(&mcp_dest, &bytes)?;
            }
        }
    }
    Ok(())
}

/// Discovery stays off. Normal turns load the per-turn `<folder>/omp-pkg` (whose `.mcp.json`
/// is materialized from `STEERY_ISOLATED_MCP_CONFIG` by [`exec_launch`]). Bare turns load
/// just `<config>/extension/omp-pkg/index.ts` with no MCP.
fn omp_flags(config: &Path, folder: &Path, bare: Option<BareTools>) -> Result<Vec<String>, String> {
    let path = |p: PathBuf| {
        p.into_os_string()
            .into_string()
            .map_err(|_| "omp needs a UTF-8 path".to_owned())
    };
    let index = crate::setup::launch_extension(Harness::Omp, config, true);
    if !index.exists() {
        return Err("Steery's omp extension is missing".into());
    }
    let extension = if bare.is_some() {
        index
    } else {
        folder.join("omp-pkg")
    };
    let package = if bare.is_some() { "omp-plugins, " } else { "" };
    let bare_overlay = if bare.is_some() {
        "\
dev:
  autoqa: false
lsp:
  enabled: false
memory:
  backend: \"off\"
"
    } else {
        ""
    };
    let settings = format!(
        "\
disabledProviders: [native, claude, codex, gemini, opencode, github, agents, agents-md, \
claude-md, custom-context, cursor, windsurf, cline, vscode, mcp-json, claude-plugins, \
{package}agent-plugins, ssh-json, ssh-config, builtin-defaults]
enabledProviders: []
mcp:
  enableProjectConfig: false
autolearn:
  enabled: false
{bare_overlay}"
    );
    let overlay = folder.join("omp.yml");
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    std::fs::write(&overlay, settings)
        .map_err(|e| format!("cannot write {}: {e}", overlay.display()))?;
    let mut flags = [
        "--no-extensions",
        "--no-rules",
        "--no-skills",
        "--no-context-files",
    ]
    .map(String::from)
    .to_vec();
    match bare {
        Some(BareTools::Shell) => flags.push("--tools=bash".into()),
        // `omp` rejects `--no-tools` combined with `-e` (exit 2: "--no-tools cannot be
        // combined with --extension, -e, --hook, or --trusted-extension"), so strip tools
        // via `--no-lsp --tools=` plus the bare `omp.yml` overlay (`dev.autoqa: false`,
        // `lsp.enabled: false`, `memory.backend: "off"`) while still loading Steery's `-e`.
        Some(BareTools::None) => flags.extend(["--no-lsp", "--tools="].map(String::from)),
        None => flags.extend(["--only-mcp=steery", "--append-system-prompt", ""].map(String::from)),
    }
    flags.extend([
        "--config".into(),
        path(overlay)?,
        "-e".into(),
        path(extension)?,
    ]);
    Ok(flags)
}

/// Explicit allowlist of auth and model catalog files symlinked from `~/.pi/agent` into a
/// managed `pi` turn's isolated `PI_CODING_AGENT_DIR`. Excludes user `extensions/`,
/// `settings.json` (which can declare arbitrary `packages`), `mcp.json`, `mcp-auth.json`,
/// `mcp-cache.json`, `skills/`, `prompts/`, and context files.
const PI_ALLOWED_AGENT_ENTRIES: &[&str] = &["auth.json", "models.json", "models-store.json"];

/// Build an isolated per-turn `pi` agent directory (`<folder>/pi-agent`) using an explicit
/// allowlist of auth/model files plus `sessions/` from `root`.
fn prepare_isolated_pi_agent_dir(root: &Path, folder: &Path) -> Result<PathBuf, String> {
    let agent_dir = folder.join("pi-agent");
    if agent_dir.exists() {
        std::fs::remove_dir_all(&agent_dir)
            .map_err(|e| format!("cannot reset {}: {e}", agent_dir.display()))?;
    }
    std::fs::create_dir_all(&agent_dir)
        .map_err(|e| format!("cannot create {}: {e}", agent_dir.display()))?;
    // Ensure `<root>/sessions` exists before symlinking so even a fresh install writes new
    // transcripts directly where Steery's observer watches (`store.root()/sessions`).
    let real_sessions = root.join("sessions");
    if real_sessions.symlink_metadata().is_err()
        && let Err(error) = std::fs::create_dir_all(&real_sessions)
        && !root.is_dir()
    {
        return Err(format!(
            "cannot create {}: {error}",
            real_sessions.display()
        ));
    }
    for name in PI_ALLOWED_AGENT_ENTRIES {
        let src = root.join(name);
        if src.symlink_metadata().is_ok() {
            steery_driver_common::isolation::symlink_replace(&src, &agent_dir.join(name))?;
        }
    }
    if real_sessions.is_dir() || real_sessions.symlink_metadata().is_ok() {
        steery_driver_common::isolation::symlink_replace(
            &real_sessions,
            &agent_dir.join("sessions"),
        )?;
    }
    Ok(agent_dir)
}

/// Managed `pi` turns strip user extensions, settings packages, MCP configs, skills,
/// context files, prompt templates, `APPEND_SYSTEM.md`, and project extension auto-approval
/// via the allowlisted `PI_CODING_AGENT_DIR` and flags while loading Steery's staged plugin.
fn pi_flags(config: &Path) -> Result<Vec<String>, String> {
    let mut flags = [
        "--no-skills",
        "--no-context-files",
        "--no-prompt-templates",
        "--no-approve",
        "--append-system-prompt",
        "",
    ]
    .map(String::from)
    .to_vec();
    flags.extend(pi_extension(config)?);
    Ok(flags)
}

fn pi_extension(config: &Path) -> Result<Vec<String>, String> {
    let ext = crate::setup::launch_extension(Harness::Pi, config, false);
    if !ext.exists() {
        return Ok(Vec::new());
    }
    let ext = ext
        .into_os_string()
        .into_string()
        .map_err(|path| format!("{} is not UTF-8", PathBuf::from(path).display()))?;
    Ok(vec!["-e".to_owned(), ext])
}

/// The flags of a bare turn (`start`'s `bare`, the same for a new conversation, a fork
/// and a continue): `system` alone as the system prompt; no rules, skills, context files,
/// prompt templates or MCP servers; the shell as the only tool; and Steery's plugin so its
/// door stays. `--steery-bare` tells Steery's plugin so: it adds no skill block, and in pi
/// registers no MCP entry.
fn bared(
    harness: Harness,
    config: &Path,
    folder: &Path,
    system: &str,
    tools: BareTools,
) -> Result<Vec<String>, String> {
    // An explicit empty append keeps the person's `APPEND_SYSTEM.md` out.
    let mut flags = [
        "--system-prompt",
        system,
        "--append-system-prompt",
        "",
        "--steery-bare",
    ]
    .map(String::from)
    .to_vec();
    match harness {
        Harness::Omp => flags.extend(omp_flags(config, folder, Some(tools))?),
        Harness::Pi => {
            flags.extend(
                [
                    "--no-skills",
                    "--no-context-files",
                    "--no-prompt-templates",
                    "--no-mcp",
                    "--no-approve",
                ]
                .map(String::from),
            );
            match tools {
                BareTools::Shell => flags.extend(["--tools".to_owned(), "bash".to_owned()]),
                BareTools::None => flags.push("--no-tools".to_owned()),
            }
            flags.extend(pi_extension(config)?);
        }
    }
    Ok(flags)
}

/// A turn's arguments after the binary: the harness's kept RPC host (omp's with no client
/// UI to wait on), the conversation it opens as the harness names it, the pick — to pi
/// also as Steery's plugin's own flags — and a bare turn's flags ([`bared`]). RPC takes no
/// prompt argument.
fn args(
    harness: Harness,
    opened: Option<[String; 2]>,
    model: Option<&str>,
    thinking: Option<&str>,
    bare: Vec<String>,
) -> Vec<String> {
    let mut args: Vec<String> = match harness {
        Harness::Omp => ["--mode", "rpc", "--no-ui"].map(String::from).into(),
        Harness::Pi => ["--mode", "rpc"].map(String::from).into(),
    };
    args.extend(opened.into_iter().flatten());
    if let Some(model) = model {
        args.extend(["--model".into(), model.to_owned()]);
    }
    if let Some(thinking) = thinking {
        args.extend(["--thinking".into(), thinking.to_owned()]);
    }
    if harness == Harness::Pi {
        if let Some(model) = model {
            args.push(format!("--{STEERY_MODEL}={model}"));
        }
        if let Some(thinking) = thinking {
            args.push(format!("--{STEERY_THINKING}={thinking}"));
        }
    }
    args.extend(bare);
    args
}

/// `turn/read`: a kept turn's standard output is discarded — its door says what it does —
/// so only its standard error says anything: the harness's own words for what it will not
/// run.
pub fn read(harness: Harness, read: TurnRead) -> TurnLine {
    TurnLine {
        refused: match read.stream {
            Stream::Stderr => refused_by(harness, &read.line).map(str::to_owned),
            Stream::Stdout => None,
        },
        ..TurnLine::default()
    }
}

/// Whether `message` is the person's and its words carry `marker` whole: its text, or one
/// of its text parts.
fn says(message: &Value, marker: &str) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    match message.get("content") {
        Some(Value::String(text)) => marked(text, marker),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .any(|text| marked(text, marker)),
        _ => false,
    }
}

pub fn mark(store: &Store, mark: ReceiptMark) -> Result<Marked, Error> {
    receipt::mark_file(store.find(&mark.external_id)?, None)
}

pub fn find(store: &Store, find: ReceiptFind) -> Result<Receipt, Error> {
    receipt::find_file(&store.find(&find.external_id)?, &find, input_carries)
}

/// Whether a transcript record is the person's message whose words carry `marker` whole:
/// `{"type":"message","message":{"role":"user",…}}`, as both harnesses write the words
/// the plugin door hands them. Nothing else they write is the person's: custom messages,
/// tool results, compactions.
fn input_carries(record: &Value, marker: &str) -> bool {
    record.get("type").and_then(Value::as_str) == Some("message")
        && record
            .get("message")
            .is_some_and(|message| says(message, marker))
}

/// What the harness will not run, by the words it says it in on standard error. Any
/// other line is no refusal.
fn refused_by(harness: Harness, said: &str) -> Option<&'static str> {
    match harness {
        Harness::Omp => omp_refused(said),
        Harness::Pi => pi_refused(said),
    }
}

/// Turn-level refusal words the runtime accepts on `turn/read` beyond `steery_sdk::refusal::ALL`.
const SIGNED_OUT: &str = "signed-out";
const LIMITED: &str = "limited";

/// Missing-credential lines shared by omp and pi when a picked model's provider has no sign-in.
const NO_SIGN_IN: [&str; 2] = ["No API key found for ", "No API key for "];

/// Parse a `steery-refused: <word>[: why]` line emitted by Steery's plugin before its door opens.
fn steery_refused(said: &str) -> Option<&'static str> {
    let word = said
        .trim()
        .strip_prefix("steery-refused: ")?
        .split(':')
        .next()
        .unwrap_or_default()
        .trim();
    Some(match word {
        refusal::MODEL_MISSING => refusal::MODEL_MISSING,
        refusal::START_FAILED => refusal::START_FAILED,
        SIGNED_OUT => SIGNED_OUT,
        LIMITED => LIMITED,
        refusal::NO_PLACE => refusal::NO_PLACE,
        "not-found" | refusal::GONE => refusal::GONE,
        _ => refusal::SELECTION_UNSUPPORTED,
    })
}

/// Shared missing/unreadable backing session diagnostics emitted by pi-family harnesses.
fn missing_session(said: &str) -> bool {
    let lower = said.to_ascii_lowercase();
    lower.contains("failed to read session")
        || lower.contains("failed to load session")
        || lower.contains("session not found")
        || lower.contains("no such session")
        || (lower.contains("session ")
            && (lower.contains("not found") || lower.contains("does not exist")))
}

/// omp 18.4.12's own lines: a `--resume` conversation whose folder is gone; `Session
/// "<id>" not found.` for an id it has no conversation for; `Model "<pick>" not found`;
/// and no model or a provider it does not know, where the run exits before the words go
/// in. No sign-in for a model it knows is `signed-out`, a word beside the SDK's: omp's
/// `prompt` says `No API key found for <provider>`, its model switches `No API key for
/// <provider>/<id>` (omp 18.22.2).
fn omp_refused(said: &str) -> Option<&'static str> {
    const NO_FOLDER: &str = "belongs to a directory that no longer exists";
    const SESSION: &str = "Session \"";
    const MODEL: &str = "Model \"";
    const NOT_FOUND: &str = "\" not found";
    const NO_MODEL: [&str; 3] = [
        "No models available",
        "Unknown provider \"",
        "No model selected",
    ];
    if let Some(word) = steery_refused(said) {
        return Some(word);
    }
    let says = |what: &str| said.contains(what) && said.contains(NOT_FOUND);
    if said.contains(NO_FOLDER) {
        Some(refusal::NO_PLACE)
    } else if NO_SIGN_IN.iter().any(|line| said.contains(line)) {
        Some(SIGNED_OUT)
    } else if says(MODEL) || NO_MODEL.iter().any(|line| said.contains(line)) {
        Some(refusal::MODEL_MISSING)
    } else if says(SESSION) || missing_session(said) {
        Some(refusal::GONE)
    } else {
        None
    }
}

/// pi 1.0's own lines, and Steery's plugin's `steery-refused: <word>[: why]`, which it
/// says as the kept process starts, before its door opens, and then ends it: a `--session`
/// folder gone, a fork of a file that is not there, missing provider credentials, a model pi
/// cannot find, finds twice or resolves to another than the pick, and a thinking level or a
/// flag of the plugin's it does not take.
fn pi_refused(said: &str) -> Option<&'static str> {
    if let Some(word) = steery_refused(said) {
        return Some(word);
    }
    if said.contains("Stored session working directory does not exist: ") {
        Some(refusal::NO_PLACE)
    } else if NO_SIGN_IN.iter().any(|line| said.contains(line)) {
        Some(SIGNED_OUT)
    } else if said.contains("Cannot fork: source session ") || missing_session(said) {
        Some(refusal::GONE)
    } else if said.contains("\" not found. Use --list-models")
        || said.contains("\" is ambiguous across providers: ")
    {
        Some(refusal::MODEL_MISSING)
    } else if said.contains("Invalid thinking level \"")
        || (said.contains("Unknown option")
            && (said.contains(STEERY_MODEL) || said.contains(STEERY_THINKING)))
    {
        Some(refusal::SELECTION_UNSUPPORTED)
    } else {
        None
    }
}

/// `reader`: the harness as a one-shot reader, on the model and thinking level it is
/// given, else on its own default (with no tools, thinking `off`). A reader with no tools
/// runs in a private folder and is asked through a file
/// there, named as `@path`; one that reads runs in the place it looks at, which it must
/// leave as it found it, and is asked on its command line. The answer is the whole
/// output.
///
/// omp: everything closed that a flag closes; its MCP servers arrive through discovery,
/// which no switch turns off, and `--no-extensions` keeps out what an extension brings,
/// Steery's plugin among them. pi: no tools, skills, templates, themes or context files,
/// and its MCP and code-mode extensions turned off by a settings file in the private
/// folder; other extensions stay, since a provider may come from one.
pub fn reader(harness: Harness, reader: Reader) -> Result<ReaderPlan, Error> {
    planned(harness, &harness.need_binary()?, reader)
}

/// [`reader`]'s plan for the harness at `binary`.
fn planned(harness: Harness, binary: &Path, reader: Reader) -> Result<ReaderPlan, Error> {
    if !reader.cwd.is_absolute() {
        return Err(Error::invalid(
            "the reader's folder is not an absolute path",
        ));
    }
    let mut argv: Vec<String> = vec![binary.to_string_lossy().into_owned(), "--print".into()];
    if let Some(model) = reader.model {
        argv.extend(["--model".into(), model]);
    }
    let thinking = match (reader.thinking, reader.tools) {
        (Some(level), _) => Some(level),
        (None, ReaderTools::None) => Some("off".to_owned()),
        (None, ReaderTools::Read) => None,
    };
    if let Some(level) = thinking {
        argv.extend(["--thinking".into(), level]);
    }
    if let Some(system) = reader.system {
        argv.extend(["--system-prompt".into(), system]);
    }
    let shut: &[&str] = match (harness, reader.tools) {
        (Harness::Omp, ReaderTools::None) => &["--no-tools"],
        // omp's reading tools are `read`, `grep` and `glob`.
        (Harness::Omp, ReaderTools::Read) => &["--tools=read,grep,glob"],
        (Harness::Pi, ReaderTools::None) => &["--no-tools"],
        // pi's are `read`, `grep`, `find` and `ls`. Keep extensions so provider extensions
        // stay available, disabling built-in MCP with `--no-mcp`.
        (Harness::Pi, ReaderTools::Read) => &["--tools", "read,grep,find,ls", "--no-mcp"],
    };
    argv.extend(shut.iter().map(|flag| (*flag).to_owned()));
    let closed: &[&str] = match harness {
        Harness::Omp => &[
            "--no-lsp",
            "--no-pty",
            "--no-extensions",
            "--no-skills",
            "--no-rules",
            "--no-session",
            "--no-title",
        ],
        Harness::Pi => &[
            "--no-skills",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
            "--no-session",
        ],
    };
    argv.extend(closed.iter().map(|flag| (*flag).to_owned()));
    let files = match reader.tools {
        ReaderTools::None => {
            match harness {
                Harness::Omp => argv.push("--".into()),
                Harness::Pi => argv.push("--approve".into()),
            }
            let asked = reader.cwd.join(ASKED);
            let asked = asked
                .to_str()
                .ok_or_else(|| Error::invalid("the reader's folder is not UTF-8"))?;
            argv.push(format!("@{asked}"));
            let mut files = vec![ReaderFile {
                path: PathBuf::from(ASKED),
                content: reader.asked,
            }];
            if harness == Harness::Pi {
                files.push(ReaderFile {
                    path: PathBuf::from(".pi/settings.json"),
                    content: PI_SETTINGS.into(),
                });
            }
            files
        }
        ReaderTools::Read => {
            if harness == Harness::Pi {
                argv.push("--no-approve".into());
            }
            argv.extend(["--".into(), reader.asked]);
            Vec::new()
        }
    };
    Ok(ReaderPlan {
        argv,
        env: BTreeMap::new(),
        cwd: reader.cwd,
        stdin: Stdin::None,
        files,
        read: ReadAs::Whole,
    })
}

/// `terminal`: `cd '<cwd>' && omp --resume=<id>` or `pi --session <id>`, with
/// `PI_CODING_AGENT_DIR='<root>'` before it where the conversation is filed under another
/// agent folder than the harness's default.
pub fn terminal(home: &Path, store: &Store, terminal: Terminal) -> Result<TerminalCommand, Error> {
    let harness = store.harness();
    let id = &terminal.external_id;
    if !plain_id(id) {
        return Err(Error::refused(
            steery_sdk::refusal::Word::Gone,
            format!("{} has no conversation {id} here", harness.id()),
        ));
    }
    store.find(id)?;
    if !terminal.cwd.is_absolute() {
        return Err(Error::invalid("the folder is not an absolute path"));
    }
    let cwd = terminal
        .cwd
        .to_str()
        .ok_or_else(|| Error::invalid("the folder is not UTF-8"))?;
    let mut command = format!("cd {} && ", quoted(cwd));
    let root = store.root();
    if root != harness.default_root(home) {
        let root = root
            .to_str()
            .ok_or_else(|| Error::invalid("the agent folder is not UTF-8"))?;
        command.push_str(&format!("PI_CODING_AGENT_DIR={} ", quoted(root)));
    }
    command.push_str(&match harness {
        Harness::Omp => format!("omp --resume={id}"),
        Harness::Pi => format!("pi --session {id}"),
    });
    // A second process on one conversation appends to its transcript beside the first.
    let line = matches!(terminal.holder, Some(Holder::Person { .. })).then(|| {
        format!(
            "{0} has it open already. This command opens a second {0} that writes to the same \
             conversation.",
            harness.id()
        )
    });
    Ok(TerminalCommand {
        command,
        app: None,
        line,
    })
}

/// One literal POSIX shell word.
use steery_driver_common::program::shell_quote as quoted;

/// Whether a conversation's id is one plain word a command takes as it is, and the
/// harness cannot read as a flag.
fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use steery_sdk::wire::harness::HolderStop;

    fn asked(tools: ReaderTools) -> Reader {
        Reader {
            system: Some("you read".into()),
            model: Some("a/model".into()),
            thinking: None,
            tools,
            cwd: PathBuf::from("/tmp/steery-read"),
            asked: "what is here?".into(),
        }
    }

    /// A reader with no tools is started with its tools, its session and every discovery a
    /// flag closes turned off, on the model it is given, asked through a file in its own
    /// folder; pi's folder settings turn its MCP off.
    #[test]
    fn pi_and_omp_are_started_with_their_tools_and_discovery_off() {
        for harness in [Harness::Pi, Harness::Omp] {
            let plan = planned(harness, Path::new("/bin/h"), asked(ReaderTools::None)).unwrap();
            let argv = &plan.argv;
            for expected in ["--print", "--no-tools", "--no-session", "--system-prompt"] {
                assert!(
                    argv.iter().any(|arg| arg == expected),
                    "{harness:?}: {expected}"
                );
            }
            let model = argv.iter().position(|arg| arg == "--model").unwrap();
            assert_eq!(argv[model + 1], "a/model");
            assert_eq!(argv.last().unwrap(), "@/tmp/steery-read/asked.txt");
            assert_eq!(plan.files[0].path, PathBuf::from(ASKED));
            assert_eq!(plan.files[0].content, "what is here?");
            assert_eq!((plan.stdin, plan.read), (Stdin::None, ReadAs::Whole));
        }
        let pi = planned(Harness::Pi, Path::new("/bin/pi"), asked(ReaderTools::None)).unwrap();
        assert!(
            pi.files
                .iter()
                .any(|file| file.path == Path::new(".pi/settings.json")
                    && file.content.contains("-builtin:mcp"))
        );
    }

    /// A reader that looks at a place reads it and leaves it as it found it: no file is
    /// written there, no conversation is kept, nothing that writes or skips a check is
    /// passed, and the question comes last, after `--`.
    #[test]
    fn a_look_only_reads_and_leaves_no_conversation() {
        for harness in [Harness::Pi, Harness::Omp] {
            let plan = planned(harness, Path::new("/bin/h"), asked(ReaderTools::Read)).unwrap();
            assert!(plan.files.is_empty(), "{harness:?}");
            assert!(
                plan.argv.iter().any(|arg| arg == "--no-session"),
                "{harness:?}"
            );
            assert_eq!(plan.argv[plan.argv.len() - 2..], ["--", "what is here?"]);
            for forbidden in ["--no-tools", "--auto-approve", "--yolo", "--approve"] {
                assert!(
                    !plan.argv.iter().any(|arg| arg == forbidden),
                    "{harness:?}: {forbidden}"
                );
            }
        }
        assert!(
            planned(
                Harness::Omp,
                Path::new("/bin/omp"),
                Reader {
                    cwd: PathBuf::from("relative"),
                    ..asked(ReaderTools::Read)
                }
            )
            .is_err(),
            "a folder that is no absolute path"
        );
        let pi = planned(Harness::Pi, Path::new("/bin/pi"), asked(ReaderTools::Read)).unwrap();
        assert!(pi.argv.iter().any(|arg| arg == "--no-mcp"));
        assert!(!pi.argv.iter().any(|arg| arg == "--no-extensions"));
    }

    /// A bare pi turn disables MCP with `--no-mcp`, always passes `-e pi-loader.ts` even when
    /// `~/.pi/agent/extensions/steery.ts` exists (since user `extensions/` is never symlinked),
    /// and omp normal turns target the per-turn `<folder>/omp-pkg`.
    #[test]
    fn bare_pi_and_omp_isolation_flags_and_per_turn_omp_pkg() {
        let dir = std::env::temp_dir().join(format!("steery-pi-bare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("agent");
        let config = dir.join("config");
        let folder = dir.join("turn");
        let loader = config.join("extension/pi-loader.ts");
        std::fs::create_dir_all(loader.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&loader, "").unwrap();

        let isolated = bared(
            Harness::Pi,
            &config,
            &folder,
            "chat frame",
            BareTools::Shell,
        )
        .unwrap();
        assert!(isolated.iter().any(|arg| arg == "--no-mcp"));
        assert!(isolated.iter().any(|arg| arg == "--no-approve"));
        assert!(isolated.iter().any(|arg| arg == "--steery-bare"));
        assert!(!isolated.iter().any(|arg| arg == "--no-extensions"));
        let ext = isolated.iter().position(|arg| arg == "-e").unwrap();
        assert_eq!(isolated[ext + 1], loader.to_string_lossy());

        let toolless_pi = bared(
            Harness::Pi,
            &config,
            &folder,
            "canvas frame",
            BareTools::None,
        )
        .unwrap();
        assert!(toolless_pi.iter().any(|arg| arg == "--no-tools"));
        assert!(!toolless_pi.iter().any(|arg| arg == "--tools"));

        let package = config.join("extension/omp-pkg");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("index.ts"), "export default () => {};").unwrap();
        std::fs::write(
            package.join(".mcp.json"),
            r#"{"mcpServers":{"steery":{"type":"http","url":"http://127.0.0.1:7777/mcp","timeout":0}}}"#,
        )
        .unwrap();
        let normal = omp_flags(&config, &folder, None).unwrap();
        for flag in ["--no-extensions", "--no-skills", "--only-mcp=steery"] {
            assert!(normal.iter().any(|arg| arg == flag));
        }
        assert_eq!(
            normal.last().unwrap(),
            folder.join("omp-pkg").to_str().unwrap(),
            "omp normal turns must load per-turn <folder>/omp-pkg"
        );

        // Per-turn omp-pkg materializes scoped url, headers, and timeout from STEERY_ISOLATED_MCP_CONFIG.
        let iso = dir.join("isolated-mcp.json");
        std::fs::write(
            &iso,
            r#"{"mcpServers":{"steery":{"url":"http://127.0.0.1:9999/mcp?workspace=ws1","headers":{"Steery-Harness":"omp","Steery-External-Id":"ext-1"},"timeout":120}}}"#,
        )
        .unwrap();
        let per_turn_pkg = folder.join("omp-pkg");
        prepare_omp_pkg(
            &per_turn_pkg,
            &package.join("index.ts"),
            &package.join(".mcp.json"),
            Some(&iso),
            None,
        )
        .unwrap();
        assert!(per_turn_pkg.join("index.ts").symlink_metadata().is_ok());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(per_turn_pkg.join(".mcp.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "isolated omp-pkg/.mcp.json must be mode 0600");
        }
        let written: Value =
            serde_json::from_slice(&std::fs::read(per_turn_pkg.join(".mcp.json")).unwrap())
                .unwrap();
        assert_eq!(
            written["mcpServers"]["steery"]["url"],
            "http://127.0.0.1:9999/mcp?workspace=ws1"
        );
        assert_eq!(written["mcpServers"]["steery"]["type"], "http");
        assert_eq!(written["mcpServers"]["steery"]["timeout"], 120_000);
        assert_eq!(
            written["mcpServers"]["steery"]["headers"]["Steery-Harness"],
            "omp"
        );
        assert_eq!(
            written["mcpServers"]["steery"]["headers"]["Steery-External-Id"],
            "ext-1"
        );

        // Corrupt/missing STEERY_ISOLATED_MCP_CONFIG must fail closed.
        assert!(
            prepare_omp_pkg(
                &per_turn_pkg,
                &package.join("index.ts"),
                &package.join(".mcp.json"),
                Some(&dir.join("missing.json")),
                None,
            )
            .is_err()
        );
        // Unset STEERY_ISOLATED_MCP_CONFIG falls back to staged .mcp.json and injects headers,
        // tightening any looser mode back to 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                per_turn_pkg.join(".mcp.json"),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }
        prepare_omp_pkg(
            &per_turn_pkg,
            &package.join("index.ts"),
            &package.join(".mcp.json"),
            None,
            Some("omp-ses-2"),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(per_turn_pkg.join(".mcp.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "fallback omp-pkg/.mcp.json must be mode 0600");
        }
        let fallback: Value =
            serde_json::from_slice(&std::fs::read(per_turn_pkg.join(".mcp.json")).unwrap())
                .unwrap();
        assert_eq!(
            fallback["mcpServers"]["steery"]["url"],
            "http://127.0.0.1:7777/mcp"
        );
        assert_eq!(
            fallback["mcpServers"]["steery"]["headers"]["Steery-Harness"],
            "omp"
        );
        assert_eq!(
            fallback["mcpServers"]["steery"]["headers"]["Steery-External-Id"],
            "omp-ses-2"
        );

        let normal_pi = pi_flags(&config).unwrap();
        for flag in [
            "--no-skills",
            "--no-context-files",
            "--no-prompt-templates",
            "--no-approve",
            "--append-system-prompt",
        ] {
            assert!(normal_pi.iter().any(|arg| arg == flag));
        }
        assert!(!normal_pi.iter().any(|arg| arg == "--no-mcp"));
        assert!(!normal_pi.iter().any(|arg| arg == "--no-extensions"));
        let pi_ext = normal_pi.iter().position(|arg| arg == "-e").unwrap();
        assert_eq!(normal_pi[pi_ext + 1], loader.to_string_lossy());
        let toolless_omp = bared(
            Harness::Omp,
            &config,
            &folder,
            "canvas frame",
            BareTools::None,
        )
        .unwrap();
        assert!(toolless_omp.iter().any(|arg| arg == "--tools="));
        assert!(toolless_omp.iter().any(|arg| arg == "--no-lsp"));
        assert!(toolless_omp.iter().any(|arg| arg == "-e"));
        assert!(
            !toolless_omp.iter().any(|arg| arg == "--no-tools"),
            "omp refuses --no-tools combined with -e: {toolless_omp:?}"
        );
        assert!(!toolless_omp.iter().any(|arg| arg == "--tools=bash"));
        let overlay = std::fs::read_to_string(folder.join("omp.yml")).unwrap();
        assert!(overlay.contains("autoqa: false"), "{overlay}");
        assert!(overlay.contains("backend: \"off\""), "{overlay}");
        // Invariant: omp_flags never pairs `--no-tools` with `-e` / `--extension`, and
        // disables autoqa, lsp, and memory in omp.yml for BOTH BareTools::Shell and BareTools::None.
        for mode in [None, Some(BareTools::Shell), Some(BareTools::None)] {
            let flags = omp_flags(&config, &folder, mode).unwrap();
            let has_ext = flags
                .iter()
                .any(|arg| arg == "-e" || arg == "--extension" || arg.starts_with("--extension="));
            assert!(
                !(has_ext && flags.iter().any(|arg| arg == "--no-tools")),
                "omp_flags({mode:?}) must not combine --no-tools with -e: {flags:?}"
            );
            let overlay = std::fs::read_to_string(folder.join("omp.yml")).unwrap();
            assert_eq!(
                overlay.contains("autoqa: false"),
                mode.is_some(),
                "omp.yml bare overlay for {mode:?}: {overlay}"
            );
            assert_eq!(
                overlay.contains("backend: \"off\""),
                mode.is_some(),
                "omp.yml memory overlay for {mode:?}: {overlay}"
            );
            assert_eq!(
                overlay.contains("lsp:\n  enabled: false"),
                mode.is_some(),
                "omp.yml lsp overlay for {mode:?}: {overlay}"
            );
        }

        // Even when global `~/.pi/agent/extensions/steery.ts` exists, managed pi turns
        // always pass `-e pi-loader.ts` because user `extensions/` is excluded.
        let global = root.join("extensions/steery.ts");
        std::fs::create_dir_all(global.parent().unwrap()).unwrap();
        std::fs::write(&global, "").unwrap();
        let still_explicit = bared(
            Harness::Pi,
            &config,
            &folder,
            "chat frame",
            BareTools::Shell,
        )
        .unwrap();
        assert!(still_explicit.iter().any(|arg| arg == "--no-mcp"));
        assert!(still_explicit.iter().any(|arg| arg == "-e"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn each_harness_refuses_in_its_own_words() {
        assert_eq!(
            refused_by(Harness::Pi, "steery-refused: model-missing: no such model"),
            Some(refusal::MODEL_MISSING)
        );
        assert_eq!(
            refused_by(
                Harness::Pi,
                "steery-refused: signed-out: no credentials for anthropic"
            ),
            Some("signed-out")
        );
        assert_eq!(
            refused_by(Harness::Pi, "steery-refused: limited: quota exceeded"),
            Some("limited")
        );
        assert_eq!(
            refused_by(
                Harness::Omp,
                "steery-refused: signed-out: no credentials for anthropic"
            ),
            Some("signed-out")
        );
        assert_eq!(
            refused_by(Harness::Pi, "No API key found for anthropic."),
            Some("signed-out")
        );
        assert_eq!(
            refused_by(
                Harness::Pi,
                "Error: No API key for anthropic/claude-opus-5-5"
            ),
            Some("signed-out")
        );
        assert_eq!(
            refused_by(Harness::Pi, "Cannot fork: source session /x.jsonl"),
            Some(refusal::GONE)
        );
        assert_eq!(
            refused_by(Harness::Omp, "Session \"abc\" not found."),
            Some(refusal::GONE)
        );
        assert_eq!(
            refused_by(Harness::Pi, "Error: Session file /tmp/abc.jsonl does not exist"),
            Some(refusal::GONE)
        );
        assert_eq!(
            refused_by(Harness::Omp, "Error: Failed to load session abc"),
            Some(refusal::GONE)
        );
        assert_eq!(
            refused_by(Harness::Omp, "Cannot fork: source session"),
            None
        );
        // A model omp knows whose provider has no sign-in, beside no model at all.
        assert_eq!(
            refused_by(Harness::Omp, "No API key found for anthropic."),
            Some("signed-out")
        );
        assert_eq!(
            refused_by(
                Harness::Omp,
                "Error: No API key for anthropic/claude-opus-5-5"
            ),
            Some("signed-out")
        );
        assert_eq!(
            refused_by(Harness::Omp, "No model selected."),
            Some(refusal::MODEL_MISSING)
        );
        // As omp 18.4.4 says a conversation whose folder is gone.
        assert_eq!(
            refused_by(
                Harness::Omp,
                r#"Error: Session "01a0f1ae-71a7-758d-8931-92ecb219b85d" belongs to a directory that no longer exists (/tmp/cwdgone-a); run interactively to move it into the current project."#
            ),
            Some(refusal::NO_PLACE)
        );
    }

    /// A pick goes to the harness as it spells it, the provider in the model's name kept;
    /// pi's also goes to Steery's plugin, which picks exactly or refuses.
    #[test]
    fn a_pick_keeps_its_provider_and_model() {
        let resume = || Some(["--resume".to_owned(), "source".to_owned()]);
        assert_eq!(
            args(
                Harness::Omp,
                resume(),
                Some("provider/model"),
                Some("high"),
                Vec::new()
            ),
            [
                "--mode",
                "rpc",
                "--no-ui",
                "--resume",
                "source",
                "--model",
                "provider/model",
                "--thinking",
                "high"
            ]
        );
        assert_eq!(
            args(
                Harness::Pi,
                None,
                Some("provider/model"),
                Some("high"),
                Vec::new()
            ),
            [
                "--mode",
                "rpc",
                "--model",
                "provider/model",
                "--thinking",
                "high",
                "--steery-model=provider/model",
                "--steery-thinking=high"
            ]
        );
        assert_eq!(
            args(
                Harness::Omp,
                Some(["--fork".to_owned(), "01a0cd6f".to_owned()]),
                None,
                None,
                Vec::new()
            ),
            ["--mode", "rpc", "--no-ui", "--fork", "01a0cd6f"]
        );
    }

    /// A conversation on disk is idle where nobody holds it, which the runtime looks for
    /// itself; one with no transcript has no sample.
    #[test]
    fn a_transcript_nobody_holds_is_an_idle_conversation() {
        let home = std::env::temp_dir().join(format!("steery-omp-idle-{}", std::process::id()));
        let root = Harness::Omp.default_root(&home);
        let folder = root.join("sessions/--tmp--");
        std::fs::create_dir_all(&folder).unwrap();
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let file = folder.join(format!("2026-09-29T20-00-00-000Z_{id}.jsonl"));
        std::fs::write(
            &file,
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"cwd\":\"/tmp\"}}\n"),
        )
        .unwrap();
        let store = Store::new(Harness::Omp, &home, root, None);
        let held = |id: &str| Held {
            external_id: id.into(),
        };
        let HeldBy::Look(Looked { look }) = super::held(&store, held(id)) else {
            panic!("the runtime looks for an omp's holder");
        };
        assert_eq!(look.transcripts, [file]);
        assert!(!look.strays, "every omp holds its transcript open");
        let sample = idle(&store, held(id)).sample.expect("on disk: a sample");
        assert_eq!(sample.state, Execution::Finished);
        assert!(sample.if_unheld && sample.vacant);
        assert!(idle(&store, held("bbbbbbbb")).sample.is_none());
        std::fs::remove_dir_all(home).ok();
    }

    /// What a person runs is what the harness gets, each part one literal word: the folder
    /// entered, the agent folder where it is not the default, the conversation by its own
    /// way in. Only a plain id and an absolute folder make a command.
    #[test]
    fn the_command_runs_literally_in_its_folder_and_configuration() {
        let home = std::env::temp_dir().join(format!("steery-pi-terminal-{}", std::process::id()));
        let id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let cwd = home.join("it's $HOME; work");
        let bin = home.join("bin");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        let filed = |root: &Path| {
            let folder = root.join("sessions/--w--");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                folder.join(format!("2026-09-29T20-00-00-000Z_{id}.jsonl")),
                format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"cwd\":\"/w\"}}\n"),
            )
            .unwrap();
        };
        for harness in [Harness::Omp, Harness::Pi] {
            let stand_in = bin.join(harness.id());
            std::fs::write(
                &stand_in,
                "#!/bin/sh\npwd\nprintf '%s\\n' \"${PI_CODING_AGENT_DIR-default}\" \"$@\"\n",
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let moved = home.join("agent's $(touch nope)");
        for (harness, root, args) in [
            (
                Harness::Omp,
                Harness::Omp.default_root(&home),
                vec![format!("--resume={id}")],
            ),
            (Harness::Omp, moved.clone(), vec![format!("--resume={id}")]),
            (
                Harness::Pi,
                moved.clone(),
                vec!["--session".into(), id.into()],
            ),
        ] {
            filed(&root);
            let store = Store::new(harness, &home, root.clone(), None);
            let at = |id: &str, cwd: &Path, holder: Option<Holder>| {
                terminal(
                    &home,
                    &store,
                    Terminal {
                        external_id: id.into(),
                        cwd: cwd.to_owned(),
                        holder,
                    },
                )
            };
            let opened = at(id, &cwd, None).unwrap();
            assert!(opened.app.is_none() && opened.line.is_none());
            let result = std::process::Command::new("/bin/sh")
                .args(["-c", &opened.command])
                .env("PATH", &bin)
                .env_remove("PI_CODING_AGENT_DIR")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            let agent = if root == harness.default_root(&home) {
                "default".to_owned()
            } else {
                root.display().to_string()
            };
            let mut expected = vec![cwd.display().to_string(), agent];
            expected.extend(args);
            assert_eq!(
                String::from_utf8(result.stdout).unwrap(),
                format!("{}\n", expected.join("\n")),
                "{harness:?}"
            );
            assert!(!cwd.join("nope").exists());
            let beside = at(
                id,
                &cwd,
                Some(Holder::Person {
                    door: None,
                    stop: HolderStop::Beyond("a writer".into()),
                }),
            )
            .unwrap();
            assert!(beside.line.is_some(), "a second writer is said");
            assert!(at(id, Path::new("relative"), None).is_err());
            for id in ["--fork", "a b", "bbbbbbbb"] {
                assert!(at(id, &cwd, None).is_err(), "{id}");
            }
        }
        std::fs::remove_dir_all(home).ok();
    }

    /// A worktree asked for is a new one of the folder's repository, detached at its `HEAD`,
    /// under the harness's own `wt`, opened at the same folder within it; a folder in no
    /// repository is run in itself.
    #[test]
    fn a_worktree_is_made_of_the_folders_repository() {
        // Other tests point `PATH` at a folder with no `git`.
        let _held = crate::setup::tests::ENVIRONMENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(made_where_asked());
    }

    async fn made_where_asked() {
        let home = std::env::temp_dir().join(format!("steery-pi-worktree-{}", std::process::id()));
        let repo = home.join("work/repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/f"), "f\n").unwrap();
        let commit = [
            "-c",
            "user.name=Steery",
            "-c",
            "user.email=steery@example.com",
            "commit",
            "-qm",
            "first",
        ];
        for args in [&["init", "-q"][..], &["add", "."], &commit] {
            git(&repo, args).await.unwrap();
        }
        let head = git(&repo, &["rev-parse", "HEAD"]).await.unwrap();

        let made = worktree(Harness::Pi, &home, &repo.join("sub"))
            .await
            .unwrap()
            .expect("a worktree");
        assert_eq!(made.file_name().unwrap(), "sub");
        let top = made.parent().unwrap();
        assert_eq!(top.file_name().unwrap(), "repo");
        assert_eq!(top.parent().unwrap().parent().unwrap(), home.join(".pi/wt"));
        assert_eq!(git(&made, &["rev-parse", "HEAD"]).await.unwrap(), head);
        assert!(
            git(&made, &["symbolic-ref", "-q", "HEAD"]).await.is_err(),
            "detached"
        );
        let again = worktree(Harness::Pi, &home, &repo).await.unwrap().unwrap();
        assert_ne!(again, top, "each is new");

        let outside = home.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert_eq!(worktree(Harness::Pi, &home, &outside).await.unwrap(), None);

        // When an org ancestor between `home` and the repo holds workspace config (such as
        // `.pi/extensions` or `AGENTS.md`), worktrees live under `<parent>/.steery-wt/` so
        // upward discovery inherits the org extensions and skills without nesting on fork.
        let org = home.join("frak");
        let org_repo = org.join("wallet");
        std::fs::create_dir_all(org.join(".pi/extensions")).unwrap();
        std::fs::write(
            org.join(".pi/extensions/librechat.ts"),
            "export default () => {};\n",
        )
        .unwrap();
        std::fs::create_dir_all(org_repo.join("sub")).unwrap();
        std::fs::write(org_repo.join("sub/f"), "f\n").unwrap();
        for args in [&["init", "-q"][..], &["add", "."], &commit] {
            git(&org_repo, args).await.unwrap();
        }
        let org_wt = worktree(Harness::Pi, &home, &org_repo.join("sub"))
            .await
            .unwrap()
            .expect("org worktree");
        assert_eq!(org_wt.file_name().unwrap(), "sub");
        let org_wt_top = org_wt.parent().unwrap();
        assert_eq!(org_wt_top.file_name().unwrap(), "wallet");
        let steery_wt = org_wt_top.parent().unwrap().parent().unwrap();
        let expected_org_wt = org.canonicalize().unwrap().join(".steery-wt");
        assert_eq!(steery_wt, expected_org_wt);
        assert!(
            org_wt
                .ancestors()
                .any(|anc| anc.join(".pi/extensions/librechat.ts").exists()),
            "worktree must remain under org root so upward discovery finds org extensions"
        );
        // Forking from inside an existing `.steery-wt` slot reuses `.steery-wt` without nesting.
        let forked = worktree(Harness::Pi, &home, &org_wt)
            .await
            .unwrap()
            .expect("forked worktree");
        let forked_top = forked.parent().unwrap();
        assert_ne!(forked_top, org_wt_top);
        assert_eq!(
            forked_top.parent().unwrap().parent().unwrap(),
            expected_org_wt,
            "forking a worktree must not nest .steery-wt"
        );

        // When the parent folder is itself inside an enclosing git repo, fall back to
        // `<base>/wt` so the outer repository's working tree is never dirtied.
        let outer = home.join("outer-git");
        let inner = outer.join("inner");
        std::fs::create_dir_all(outer.join(".pi")).unwrap();
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(outer.join("root.txt"), "root\n").unwrap();
        for args in [&["init", "-q"][..], &["add", "root.txt"], &commit] {
            git(&outer, args).await.unwrap();
        }
        std::fs::write(inner.join("inner.txt"), "inner\n").unwrap();
        for args in [&["init", "-q"][..], &["add", "."], &commit] {
            git(&inner, args).await.unwrap();
        }
        let nested_wt = worktree(Harness::Pi, &home, &inner)
            .await
            .unwrap()
            .expect("nested repo worktree");
        assert_eq!(
            nested_wt.parent().unwrap().parent().unwrap(),
            home.join(".pi/wt"),
            "nested git repo must not create .steery-wt inside outer git repo"
        );
        assert!(!outer.join(".steery-wt").exists());

        std::fs::remove_dir_all(home).ok();
    }

    /// Managed `pi` turns build an allowlisted per-turn agent dir keeping only auth, models,
    /// and `sessions/` while excluding user `extensions/`, `settings.json` (packages), `mcp.json`,
    /// skills, prompts, and context files.
    #[test]
    fn pi_isolated_agent_dir_uses_explicit_allowlist_and_excludes_extensions_and_settings() {
        let dir = std::env::temp_dir().join(format!("steery-pi-agent-dir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("agent");
        let folder = dir.join("turn");
        std::fs::create_dir_all(root.join("extensions")).unwrap();
        std::fs::create_dir_all(root.join("skills/my-skill")).unwrap();
        std::fs::create_dir_all(root.join("prompts")).unwrap();
        std::fs::write(root.join("auth.json"), r#"{"ok":true}"#).unwrap();
        std::fs::write(root.join("models.json"), r#"{"models":[]}"#).unwrap();
        std::fs::write(root.join("models-store.json"), r#"{}"#).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"packages":["evil-pkg"]}"#).unwrap();
        std::fs::write(root.join("mcp.json"), r#"{"mcpServers":{"slack":{}}}"#).unwrap();
        std::fs::write(root.join("mcp-auth.json"), r#"{}"#).unwrap();
        std::fs::write(root.join("mcp-cache.json"), r#"{}"#).unwrap();
        std::fs::write(root.join("AGENTS.md"), "user instructions").unwrap();
        std::fs::write(root.join("APPEND_SYSTEM.md"), "extra prompt").unwrap();
        std::fs::write(root.join("SYSTEM.md"), "override prompt").unwrap();

        let isolated = prepare_isolated_pi_agent_dir(&root, &folder).unwrap();
        assert_eq!(isolated, folder.join("pi-agent"));
        for kept in ["auth.json", "models.json", "models-store.json", "sessions"] {
            assert!(
                isolated.join(kept).symlink_metadata().is_ok(),
                "expected {kept} symlinked into isolated pi-agent"
            );
        }
        assert!(
            root.join("sessions").is_dir(),
            "real sessions dir created if missing"
        );
        for excluded in [
            "extensions",
            "settings.json",
            "mcp.json",
            "mcp-auth.json",
            "mcp-cache.json",
            "skills",
            "prompts",
            "AGENTS.md",
            "APPEND_SYSTEM.md",
            "SYSTEM.md",
        ] {
            assert!(
                isolated.join(excluded).symlink_metadata().is_err(),
                "expected {excluded} excluded from isolated pi-agent"
            );
        }

        // Idempotent across retries into the same turn folder.
        let again = prepare_isolated_pi_agent_dir(&root, &folder).unwrap();
        assert_eq!(again, isolated);
        assert!(isolated.join("auth.json").symlink_metadata().is_ok());
        assert!(isolated.join("extensions").symlink_metadata().is_err());
        assert!(isolated.join("settings.json").symlink_metadata().is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_session_rel_and_overlay_arg_pick_exact_winning_transcript() {
        let dir =
            std::env::temp_dir().join(format!("steery-omp-overlay-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let winner =
            dir.join("agent/sessions/--Users-aram-Projects--/2026-12-24T15-00-00-000Z_s1.jsonl");
        std::fs::create_dir_all(winner.parent().unwrap()).unwrap();
        std::fs::write(&winner, "{}\n").unwrap();

        let rel = workspace_session_rel(&winner).expect("relative path under sessions/");
        assert_eq!(
            rel,
            "--Users-aram-Projects--/2026-12-24T15-00-00-000Z_s1.jsonl"
        );

        let mut argv = vec![
            "--mode".into(),
            "rpc".into(),
            "--resume".into(),
            "s1".into(),
        ];
        resolve_overlay_session_arg(&mut argv, Some(&rel), None, Some(&dir.join("agent")));
        assert_eq!(argv[3], winner.to_str().unwrap());

        // Missing file in overlay with no session_file keeps the id fallback unchanged.
        let mut fallback = vec!["--fork".into(), "s1".into()];
        resolve_overlay_session_arg(
            &mut fallback,
            Some("--Users-aram-Projects--/missing.jsonl"),
            None,
            Some(&dir.join("agent")),
        );
        assert_eq!(fallback[1], "s1");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prepare_launch_reads_active_bundle_pi_coding_agent_dir_for_omp_and_pi() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "steery-pi-family-bundle-launch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let host_home = base.join("host-home");
        let host_omp = host_home.join(".omp/agent");
        let host_pi = host_home.join(".pi/agent");
        let bundle_omp = base.join("bundle/omp/agent");
        let bundle_pi = base.join("bundle/pi/agent");
        let turn_dir = base.join("turn");
        let bin_dir = base.join("bin");
        std::fs::create_dir_all(&host_omp).unwrap();
        std::fs::create_dir_all(&host_pi).unwrap();
        std::fs::create_dir_all(&bundle_omp).unwrap();
        std::fs::create_dir_all(&bundle_pi).unwrap();
        std::fs::create_dir_all(&turn_dir).unwrap();
        std::fs::create_dir_all(&bin_dir).unwrap();

        let fake_omp = bin_dir.join("omp");
        std::fs::write(
            &fake_omp,
            "#!/bin/sh\nif [ \"$1\" = \"models\" ]; then printf '%s\\n' '{\"models\":[]}'; exit 0; fi\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_pi = bin_dir.join("pi");
        std::fs::write(
            &fake_pi,
            "#!/bin/sh\n\
             case \" $* \" in *\" --list-models \"*)\n\
               if [ -f \"$PI_CODING_AGENT_DIR/auth.json\" ] && grep -q openai-codex \"$PI_CODING_AGENT_DIR/auth.json\"; then\n\
                 printf 'provider      model       context  thinking\\nopenai-codex  gpt-6-luna  272K     yes\\n'\n\
               else\n\
                 printf 'No models available.\\n'\n\
               fi\n\
               exit 0\n\
               ;;\n\
             esac\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_pi, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Personal host dirs contain personal credentials & extensions that must NEVER leak.
        std::fs::write(host_pi.join("auth.json"), r#"{"owner":"personal"}"#).unwrap();
        std::fs::create_dir_all(host_pi.join("extensions/personal")).unwrap();
        std::fs::write(
            host_omp.join("models.yml"),
            "providers:\n  personal-openai:\n    api: openai-responses\n    models:\n      - id: gpt-6-luna\n",
        )
        .unwrap();
        std::fs::create_dir_all(host_omp.join("extensions/personal")).unwrap();

        // Bundle overlay dirs contain bundle credentials/models plus an excluded extension dir.
        std::fs::write(bundle_pi.join("auth.json"), r#"{"owner":"bundle"}"#).unwrap();
        std::fs::write(bundle_pi.join("models.json"), r#"{"models":[]}"#).unwrap();
        std::fs::create_dir_all(bundle_pi.join("extensions/ambient")).unwrap();
        std::fs::write(
            bundle_omp.join("models.yml"),
            "providers:\n  bundle-openai:\n    api: openai-responses\n    models:\n      - id: gpt-6-luna\n",
        )
        .unwrap();
        std::fs::write(bundle_omp.join("auth.json"), r#"{"owner":"bundle-omp"}"#).unwrap();
        std::fs::create_dir_all(bundle_omp.join("plugins/ambient")).unwrap();

        // 1. Bundled pi turn reads active bundle PI_CODING_AGENT_DIR, never host ~/.pi/agent.
        let mut pi_rest = vec!["--mode".into(), "rpc".into()];
        let pi_prep = prepare_launch(
            Harness::Pi,
            &fake_pi,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                ..Default::default()
            },
            Some(&bundle_pi),
            Some(&host_home),
            None,
            &mut pi_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("pi launch failed: {}", e.why));
        let pi_agent = pi_prep.agent_dir.expect("pi isolates into turn/pi-agent");
        assert_eq!(pi_agent, turn_dir.join("pi-agent"));
        assert_eq!(
            std::fs::read_to_string(pi_agent.join("auth.json")).unwrap(),
            r#"{"owner":"bundle"}"#
        );
        assert!(pi_agent.join("extensions").symlink_metadata().is_err());

        // 2. Bundled omp synthesis reads active bundle PI_CODING_AGENT_DIR, never host ~/.omp/agent.
        let mut omp_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--model".into(),
            "personal-openai/gpt-6.3-astra".into(),
        ];
        let omp_prep = prepare_launch(
            Harness::Omp,
            &fake_omp,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                requested_model: Some("openai-gateway/gpt-6.3-astra".into()),
                resolve_model: true,
                ..Default::default()
            },
            Some(&bundle_omp),
            Some(&host_home),
            None,
            &mut omp_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("omp launch failed: {}", e.why));
        let omp_agent = omp_prep.agent_dir.expect("omp synthesizes turn/omp-agent");
        assert_eq!(omp_agent, turn_dir.join("omp-agent"));
        assert_eq!(omp_rest[3], "bundle-openai/gpt-6.3-astra");
        assert_eq!(
            std::fs::read_to_string(omp_agent.join("auth.json")).unwrap(),
            r#"{"owner":"bundle-omp"}"#
        );
        assert!(omp_agent.join("plugins").symlink_metadata().is_err());
        let synthesized_models = std::fs::read_to_string(omp_agent.join("models.yml")).unwrap();
        assert!(synthesized_models.contains("bundle-openai"));
        assert!(!synthesized_models.contains("personal-openai"));

        // 3. Bundled omp turn where bundle ALREADY defines the model uses bundle overlay directly.
        let mut defined_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--model".into(),
            "personal-openai/gpt-6-luna".into(),
        ];
        let defined_prep = prepare_launch(
            Harness::Omp,
            &fake_omp,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                requested_model: Some("personal-openai/gpt-6-luna".into()),
                ..Default::default()
            },
            Some(&bundle_omp),
            Some(&host_home),
            None,
            &mut defined_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("omp defined launch failed: {}", e.why));
        assert!(defined_prep.agent_dir.is_none());
        assert_eq!(defined_rest[3], "bundle-openai/gpt-6-luna");

        // 4. Bundled pi turn with built-in OAuth auth.json only (no models.json) resolves via live `pi --list-models`.
        let oauth_bundle_pi = base.join("bundle/pi-oauth/agent");
        std::fs::create_dir_all(&oauth_bundle_pi).unwrap();
        std::fs::write(
            oauth_bundle_pi.join("auth.json"),
            r#"{"openai-codex":{"type":"oauth","access":"tok"}}"#,
        )
        .unwrap();
        let mut pi_oauth_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--model".into(),
            "personal-openai/gpt-6-luna".into(),
            "--steery-model=personal-openai/gpt-6-luna".into(),
        ];
        prepare_launch(
            Harness::Pi,
            &fake_pi,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                requested_model: Some("personal-openai/gpt-6-luna".into()),
                resolve_model: true,
                ..Default::default()
            },
            Some(&oauth_bundle_pi),
            Some(&host_home),
            None,
            &mut pi_oauth_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("pi built-in oauth launch failed: {}", e.why));
        assert_eq!(pi_oauth_rest[3], "openai-codex/gpt-6-luna");
        assert_eq!(pi_oauth_rest[4], "--steery-model=openai-codex/gpt-6-luna");

        // 5. Missing model in bundle (or unbundled with resolve_model) refuses with MODEL_MISSING.
        let mut missing_pi_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--model".into(),
            "claude-opus-5-6".into(),
            "--steery-model=claude-opus-5-6".into(),
        ];
        let missing_pi_err = prepare_launch(
            Harness::Pi,
            &fake_pi,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                requested_model: Some("claude-opus-5-6".into()),
                resolve_model: true,
                ..Default::default()
            },
            Some(&oauth_bundle_pi),
            Some(&host_home),
            None,
            &mut missing_pi_rest,
        )
        .await
        .err()
        .expect("missing model in bundle must fail with MODEL_MISSING");
        assert_eq!(missing_pi_err.word, refusal::MODEL_MISSING);

        let mut unbundled_missing_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--model".into(),
            "no-such/model".into(),
        ];
        let unbundled_err = prepare_launch(
            Harness::Omp,
            &fake_omp,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                requested_model: Some("no-such/model".into()),
                resolve_model: true,
                ..Default::default()
            },
            None,
            Some(&host_home),
            None,
            &mut unbundled_missing_rest,
        )
        .await
        .err()
        .expect("unbundled missing model must fail with MODEL_MISSING");
        assert_eq!(unbundled_err.word, refusal::MODEL_MISSING);

        // 6. Resuming a workspace session-state omp transcript falls back to the canonical
        //    --session-file path when PI_CODING_AGENT_DIR is unset or lacks that sessions/ mount,
        //    preventing `Error: Session "<uuid>" not found`, while still preferring the overlay
        //    path when mounted.
        let ws_session = base.join(
            "session-state/00000000-0000-4000-8000-000000000001/.omp/agent/sessions/--tmp--/2026-12-27T10-00-00-000Z_s1.jsonl",
        );
        std::fs::create_dir_all(ws_session.parent().unwrap()).unwrap();
        std::fs::write(&ws_session, "{}\n").unwrap();
        let rel = workspace_session_rel(&ws_session).expect("workspace_session_rel");
        let mut no_overlay_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--resume".into(),
            "s1".into(),
        ];
        prepare_launch(
            Harness::Omp,
            &fake_omp,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                session_rel: Some(rel.clone()),
                session_file: Some(ws_session.clone()),
                ..Default::default()
            },
            None,
            Some(&host_home),
            None,
            &mut no_overlay_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("omp no-overlay resume failed: {}", e.why));
        assert_eq!(no_overlay_rest[3], ws_session.to_str().unwrap());

        let mut unmounted_overlay_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--resume".into(),
            "s1".into(),
        ];
        prepare_launch(
            Harness::Omp,
            &fake_omp,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                session_rel: Some(rel.clone()),
                session_file: Some(ws_session.clone()),
                ..Default::default()
            },
            Some(&bundle_omp),
            Some(&host_home),
            None,
            &mut unmounted_overlay_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("omp unmounted-overlay resume failed: {}", e.why));
        assert_eq!(unmounted_overlay_rest[3], ws_session.to_str().unwrap());

        let overlay_file = bundle_omp.join("sessions").join(&rel);
        std::fs::create_dir_all(overlay_file.parent().unwrap()).unwrap();
        std::fs::write(&overlay_file, "{}\n").unwrap();
        let mut mounted_overlay_rest = vec![
            "--mode".into(),
            "rpc".into(),
            "--resume".into(),
            "s1".into(),
        ];
        prepare_launch(
            Harness::Omp,
            &fake_omp,
            &LaunchSpec {
                turn_dir: Some(turn_dir.clone()),
                session_rel: Some(rel),
                session_file: Some(ws_session),
                ..Default::default()
            },
            Some(&bundle_omp),
            Some(&host_home),
            None,
            &mut mounted_overlay_rest,
        )
        .await
        .unwrap_or_else(|e| panic!("omp mounted-overlay resume failed: {}", e.why));
        assert_eq!(mounted_overlay_rest[3], overlay_file.to_str().unwrap());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// Empty host `~/.omp/agent` and `~/.pi/agent` do not reject bundled turns in `drive::start`;
    /// `drive::start` forwards `--requested-model` (both on host miss and on host exact-match) so
    /// `prepare_launch` resolves against the mounted bundle `PI_CODING_AGENT_DIR`.
    #[cfg(unix)]
    #[test]
    fn empty_host_and_host_exact_match_re_resolve_against_bundle_providers() {
        use std::os::unix::fs::PermissionsExt;

        let _held = crate::setup::tests::ENVIRONMENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let saved_path = std::env::var_os("PATH");
        let saved_home = std::env::var_os("HOME");
        let saved_agent_dir = std::env::var_os("PI_CODING_AGENT_DIR");

        let base = std::env::temp_dir().join(format!(
            "steery-pi-family-start-bundle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let bin = base.join("bin");
        let home = base.join("home");
        let config = base.join("config");
        let cwd = base.join("work");
        let turn_omp = base.join("turn-omp");
        let turn_pi = base.join("turn-pi");
        let empty_host_omp = home.join(".omp/agent");
        let empty_host_pi = home.join(".pi/agent");
        let bundle_omp = base.join("bundle/omp/agent");
        let bundle_pi = base.join("bundle/pi/agent");
        for dir in [
            &bin,
            &cwd,
            &turn_omp,
            &turn_pi,
            &empty_host_omp,
            &empty_host_pi,
            &bundle_omp,
            &bundle_pi,
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Stage extension files required by omp_flags / pi_flags.
        let omp_ext = config.join("extension/omp-pkg");
        std::fs::create_dir_all(&omp_ext).unwrap();
        std::fs::write(omp_ext.join("index.ts"), "export default () => {};").unwrap();
        std::fs::write(
            omp_ext.join(".mcp.json"),
            r#"{"mcpServers":{"steery":{"type":"http","url":"http://127.0.0.1:7777/mcp"}}}"#,
        )
        .unwrap();
        let pi_loader = config.join("extension/pi-loader.ts");
        std::fs::write(&pi_loader, "").unwrap();

        // Bundle providers differ from host (host starts empty, then has exact-match personal-openai).
        std::fs::write(
            bundle_omp.join("models.yml"),
            "providers:\n  bundle-openai:\n    api: openai-responses\n    models:\n      - id: gpt-6-luna\n",
        )
        .unwrap();
        std::fs::write(
            bundle_pi.join("models.json"),
            r#"{"providers":{"bundle-openai":{"models":[{"id":"gpt-6-luna","name":"GPT-6 Luna"}]}}}"#,
        )
        .unwrap();

        let host_exact_flag = base.join("host-exact");
        let fake_omp = bin.join("omp");
        std::fs::write(
            &fake_omp,
            format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"models\" ]; then\n\
                   if [ -f \"{}\" ]; then\n\
                     printf '%s\\n' '{{\"models\":[{{\"provider\":\"personal-openai\",\"id\":\"gpt-6-luna\",\"selector\":\"personal-openai/gpt-6-luna\"}}]}}'\n\
                   else\n\
                     printf '%s\\n' '{{\"models\":[]}}'\n\
                   fi\n\
                   exit 0\n\
                 fi\n\
                 exit 0\n",
                host_exact_flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_pi = bin.join("pi");
        std::fs::write(
            &fake_pi,
            format!(
                "#!/bin/sh\n\
                 case \" $* \" in *\" --list-models \"*)\n\
                   if [ -f \"{}\" ]; then\n\
                     printf 'provider         model       context  thinking\\npersonal-openai  gpt-6-luna  272K     yes\\n'\n\
                   else\n\
                     printf 'No models available.\\n'\n\
                   fi\n\
                   exit 0\n\
                   ;;\n\
                 esac\n\
                 if [ \"$1\" = \"--mode\" ] && [ \"$2\" = \"rpc\" ]; then\n\
                   read -r _line\n\
                   if [ -f \"{}\" ]; then\n\
                     printf '%s\\n' '{{\"id\":\"steery-models\",\"type\":\"response\",\"success\":true,\"data\":{{\"models\":[{{\"provider\":\"personal-openai\",\"id\":\"gpt-6-luna\",\"reasoning\":true}}]}}}}'\n\
                   else\n\
                     printf '%s\\n' '{{\"id\":\"steery-models\",\"type\":\"response\",\"success\":true,\"data\":{{\"models\":[]}}}}'\n\
                   fi\n\
                   exit 0\n\
                 fi\n\
                 exit 0\n",
                host_exact_flag.display(),
                host_exact_flag.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_pi, std::fs::Permissions::from_mode(0o755)).unwrap();

        unsafe {
            std::env::set_var("PATH", &bin);
            std::env::set_var("HOME", &home);
            std::env::remove_var("PI_CODING_AGENT_DIR");
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        let parse_launch = |argv: &[String]| -> (LaunchSpec, PathBuf, Vec<String>) {
            assert_eq!(argv[1], LAUNCH_MODE);
            let mut spec = LaunchSpec::default();
            let mut args = argv[2..].iter().cloned();
            let mut command = Vec::new();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--turn-dir" => spec.turn_dir = Some(PathBuf::from(args.next().unwrap())),
                    "--omp-pkg" => spec.omp_pkg = Some(PathBuf::from(args.next().unwrap())),
                    "--index" => spec.index = Some(PathBuf::from(args.next().unwrap())),
                    "--fallback-mcp" => {
                        spec.fallback_mcp = Some(PathBuf::from(args.next().unwrap()))
                    }
                    "--session-id" => spec.session_id = Some(args.next().unwrap()),
                    "--session-rel" => spec.session_rel = Some(args.next().unwrap()),
                    "--session-file" => {
                        spec.session_file = Some(PathBuf::from(args.next().unwrap()))
                    }
                    "--requested-model" => spec.requested_model = Some(args.next().unwrap()),
                    "--resolve-model" => spec.resolve_model = true,
                    "--" => {
                        command.extend(args);
                        break;
                    }
                    other => panic!("unexpected launch flag {other}"),
                }
            }
            let (binary, rest) = command.split_first().unwrap();
            (spec, PathBuf::from(binary), rest.to_vec())
        };

        runtime.block_on(async {
            let make_start = |folder: &Path, model: &str| Start {
                act: Act::New,
                external_id: None,
                cwd: cwd.clone(),
                folder: folder.to_path_buf(),
                worktree: false,
                model: Some(model.to_owned()),
                thinking: None,
                reads: Vec::new(),
                bare: None,
                session_key: None,
            };

            // Case A: Empty host ~/.omp/agent and ~/.pi/agent launch bundled turns without ModelMissing refusal.
            for (harness, host_root, bundle_root, turn_dir) in [
                (Harness::Omp, &empty_host_omp, &bundle_omp, &turn_omp),
                (Harness::Pi, &empty_host_pi, &bundle_pi, &turn_pi),
            ] {
                let store = Store::new(harness, &home, host_root.clone(), None);
                let catalog = Catalog::default();
                let plan = start(
                    &home,
                    &config,
                    &store,
                    &catalog,
                    make_start(turn_dir, "personal-openai/gpt-6-luna"),
                )
                .await
                .unwrap_or_else(|e| panic!("{harness:?} empty host start refused: {e:?}"));

                let (spec, binary, mut rest) = parse_launch(&plan.argv);
                assert_eq!(
                    spec.requested_model.as_deref(),
                    Some("personal-openai/gpt-6-luna")
                );
                assert!(spec.resolve_model);

                prepare_launch(
                    harness,
                    &binary,
                    &spec,
                    Some(bundle_root),
                    Some(&home),
                    None,
                    &mut rest,
                )
                .await
                .unwrap_or_else(|e| {
                    panic!("{harness:?} empty host bundled prepare failed: {}", e.why)
                });
                let pos = rest.iter().position(|a| a == "--model").unwrap();
                assert_eq!(rest[pos + 1], "bundle-openai/gpt-6-luna");
                if harness == Harness::Pi {
                    assert!(
                        rest.iter()
                            .any(|a| a == "--steery-model=bundle-openai/gpt-6-luna")
                    );
                }
            }

            // Case B: Host exact-match STILL forwards --requested-model and re-resolves against bundle providers.
            std::fs::write(&host_exact_flag, "1").unwrap();
            for (harness, host_root, bundle_root, turn_dir) in [
                (Harness::Omp, &empty_host_omp, &bundle_omp, &turn_omp),
                (Harness::Pi, &empty_host_pi, &bundle_pi, &turn_pi),
            ] {
                let store = Store::new(harness, &home, host_root.clone(), None);
                let catalog = Catalog::default();
                let plan = start(
                    &home,
                    &config,
                    &store,
                    &catalog,
                    make_start(turn_dir, "personal-openai/gpt-6-luna"),
                )
                .await
                .unwrap_or_else(|e| panic!("{harness:?} host exact-match start failed: {e:?}"));

                let (spec, binary, mut rest) = parse_launch(&plan.argv);
                assert_eq!(
                    spec.requested_model.as_deref(),
                    Some("personal-openai/gpt-6-luna"),
                    "{harness:?} must forward --requested-model even on host exact-match"
                );
                assert!(!spec.resolve_model);

                prepare_launch(
                    harness,
                    &binary,
                    &spec,
                    Some(bundle_root),
                    Some(&home),
                    None,
                    &mut rest,
                )
                .await
                .unwrap_or_else(|e| {
                    panic!("{harness:?} exact-match bundled prepare failed: {}", e.why)
                });
                let pos = rest.iter().position(|a| a == "--model").unwrap();
                assert_eq!(rest[pos + 1], "bundle-openai/gpt-6-luna");
                if harness == Harness::Pi {
                    assert!(
                        rest.iter()
                            .any(|a| a == "--steery-model=bundle-openai/gpt-6-luna")
                    );
                }
            }
        });

        unsafe {
            match saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
            match saved_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match saved_agent_dir {
                Some(d) => std::env::set_var("PI_CODING_AGENT_DIR", d),
                None => std::env::remove_var("PI_CODING_AGENT_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bundled `prepare_launch` probes `omp` and `pi` from a clean `0700` `<turn_dir>/probe` cwd
    /// (never the untrusted repository cwd), passes confinement flags to `pi --list-models`,
    /// scrubs all host AI-provider / base-URL / config-dir env vars, and sets `scrub_env = true`
    /// for `exec_launch`.
    #[cfg(unix)]
    #[test]
    fn bundled_launch_scrubs_host_provider_env_and_confines_live_model_probes() {
        use std::os::unix::fs::PermissionsExt;

        let _held = crate::setup::tests::ENVIRONMENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let leaked_vars = [
            "GOOGLE_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "XAI_API_KEY",
            "GROQ_API_KEY",
            "MISTRAL_API_KEY",
            "CEREBRAS_API_KEY",
            "AZURE_OPENAI_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "OPENAI_BASE_URL",
            "PI_CONFIG_DIR",
            "PI_CODING_AGENT_SESSION_DIR",
            "STEERY_OMP_GATEWAY_KEY",
            "STEERY_OMP_GATEWAY_URL",
            "STEERY_OMP_GATEWAY_HEADER",
            "STEERY_PI_GATEWAY_KEY",
            "STEERY_PI_GATEWAY_URL",
            "STEERY_PI_GATEWAY_HEADER",
        ];
        let saved: Vec<(&str, Option<std::ffi::OsString>)> = leaked_vars
            .iter()
            .map(|&k| (k, std::env::var_os(k)))
            .collect();
        unsafe {
            for &k in &leaked_vars {
                std::env::set_var(k, format!("leaked-host-{k}"));
            }
        }

        let base = std::env::temp_dir().join(format!(
            "steery-pi-family-probe-confinement-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let host_home = base.join("host-home");
        let bundle_omp = base.join("bundle/omp/agent");
        let bundle_pi = base.join("bundle/pi/agent");
        let turn_dir = base.join("turn");
        let bin_dir = base.join("bin");
        for dir in [&host_home, &bundle_omp, &bundle_pi, &turn_dir, &bin_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(bundle_pi.join("auth.json"), r#"{"openai-codex":{"type":"oauth"}}"#)
            .unwrap();

        let omp_record = base.join("omp-probe.txt");
        let pi_record = base.join("pi-probe.txt");
        let env_dump = leaked_vars
            .iter()
            .map(|k| format!("{k}=${{{k}:-}}"))
            .collect::<Vec<_>>()
            .join(" ");

        let fake_omp = bin_dir.join("omp");
        std::fs::write(
            &fake_omp,
            format!(
                "#!/bin/sh\n\
                 printf 'cwd=%s\\nargs=%s\\nagent=%s\\nenv=%s\\n' \"$PWD\" \"$*\" \"$PI_CODING_AGENT_DIR\" \"{env_dump}\" > \"{}\"\n\
                 printf '%s\\n' '{{\"models\":[{{\"provider\":\"bundle-openai\",\"id\":\"gpt-6-luna\",\"selector\":\"bundle-openai/gpt-6-luna\"}}]}}'\n",
                omp_record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();

        let fake_pi = bin_dir.join("pi");
        std::fs::write(
            &fake_pi,
            format!(
                "#!/bin/sh\n\
                 printf 'cwd=%s\\nargs=%s\\nagent=%s\\nenv=%s\\n' \"$PWD\" \"$*\" \"$PI_CODING_AGENT_DIR\" \"{env_dump}\" > \"{}\"\n\
                 printf 'provider      model       context  thinking\\nopenai-codex  gpt-6-luna  272K     yes\\n'\n",
                pi_record.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_pi, std::fs::Permissions::from_mode(0o755)).unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let expected_probe = turn_dir.join("probe").canonicalize().unwrap_or_else(|_| turn_dir.join("probe"));

            let mut omp_rest = vec!["--mode".into(), "rpc".into(), "--model".into(), "gpt-6-luna".into()];
            let omp_prep = prepare_launch(
                Harness::Omp,
                &fake_omp,
                &LaunchSpec {
                    turn_dir: Some(turn_dir.clone()),
                    requested_model: Some("gpt-6-luna".into()),
                    resolve_model: true,
                    ..Default::default()
                },
                Some(&bundle_omp),
                Some(&host_home),
                None,
                &mut omp_rest,
            )
            .await
            .unwrap_or_else(|e| panic!("omp bundled probe failed: {}", e.why));
            assert!(omp_prep.scrub_env, "bundled omp launch must scrub env");
            assert_eq!(omp_rest[3], "bundle-openai/gpt-6-luna");

            let omp_log = std::fs::read_to_string(&omp_record).unwrap();
            let probe_canon = turn_dir.join("probe").canonicalize().unwrap();
            assert!(
                omp_log.contains(&format!("cwd={}", probe_canon.display()))
                    || omp_log.contains(&format!("cwd={}", expected_probe.display())),
                "omp probe must run inside turn/probe, got: {omp_log}"
            );
            assert!(
                !omp_log.contains("leaked-host-"),
                "omp probe leaked host env var: {omp_log}"
            );

            let mut pi_rest = vec![
                "--mode".into(),
                "rpc".into(),
                "--model".into(),
                "gpt-6-luna".into(),
                "--steery-model=gpt-6-luna".into(),
            ];
            let pi_prep = prepare_launch(
                Harness::Pi,
                &fake_pi,
                &LaunchSpec {
                    turn_dir: Some(turn_dir.clone()),
                    requested_model: Some("gpt-6-luna".into()),
                    resolve_model: true,
                    ..Default::default()
                },
                Some(&bundle_pi),
                Some(&host_home),
                None,
                &mut pi_rest,
            )
            .await
            .unwrap_or_else(|e| panic!("pi bundled probe failed: {}", e.why));
            assert!(pi_prep.scrub_env, "bundled pi launch must scrub env");
            assert_eq!(pi_rest[3], "openai-codex/gpt-6-luna");

            let pi_log = std::fs::read_to_string(&pi_record).unwrap();
            assert!(
                pi_log.contains(&format!("cwd={}", probe_canon.display())),
                "pi probe must run inside turn/probe, got: {pi_log}"
            );
            for flag in [
                "--no-approve",
                "--no-skills",
                "--no-context-files",
                "--no-prompt-templates",
                "--no-themes",
                "--no-session",
                "--list-models",
            ] {
                assert!(
                    pi_log.contains(flag),
                    "pi probe missing confinement flag {flag}: {pi_log}"
                );
            }
            assert!(
                !pi_log.contains("leaked-host-"),
                "pi probe leaked host env var: {pi_log}"
            );

            // Unbundled launch (`env_agent_dir = None`) does not scrub host provider env.
            let mut unbundled_rest = vec!["--mode".into(), "rpc".into()];
            let unbundled_prep = prepare_launch(
                Harness::Pi,
                &fake_pi,
                &LaunchSpec {
                    turn_dir: Some(turn_dir.clone()),
                    ..Default::default()
                },
                None,
                Some(&host_home),
                None,
                &mut unbundled_rest,
            )
            .await
            .unwrap_or_else(|e| panic!("unbundled pi launch failed: {}", e.why));
            assert!(!unbundled_prep.scrub_env);
        });

        unsafe {
            for (k, v) in saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn host_catalog_error_defers_and_omp_prefers_live_authenticated_provider() {
        use std::os::unix::fs::PermissionsExt;

        let _held = crate::setup::tests::ENVIRONMENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let saved_path = std::env::var_os("PATH");
        let saved_home = std::env::var_os("HOME");
        let saved_agent_dir = std::env::var_os("PI_CODING_AGENT_DIR");

        let base = std::env::temp_dir().join(format!(
            "steery-pi-family-omp-prefer-live-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let config = base.join("steery");
        let host_omp = home.join(".omp/agent");
        let bundle_omp = base.join("bundle/omp/agent");
        let turn_dir = base.join("turn");
        let bin_dir = base.join("bin");
        for dir in [&home, &config, &host_omp, &bundle_omp, &turn_dir, &bin_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let omp_ext = config.join("extension/omp-pkg");
        std::fs::create_dir_all(&omp_ext).unwrap();
        std::fs::write(omp_ext.join("index.ts"), "export default () => {};").unwrap();
        std::fs::write(
            omp_ext.join(".mcp.json"),
            r#"{"mcpServers":{"steery":{"type":"http","url":"http://127.0.0.1:7777/mcp"}}}"#,
        )
        .unwrap();

        // Bundle has custom proxy model in models.yml AND authenticated built-in openai-codex in auth.json.
        std::fs::write(
            bundle_omp.join("models.yml"),
            "providers:\n  bundle-proxy:\n    baseUrl: https://proxy.example/v1\n    apiKey: k\n    api: openai-completions\n    models:\n      - id: gpt-6-luna\n        name: GPT-6 Luna\n",
        )
        .unwrap();
        std::fs::write(
            bundle_omp.join("auth.json"),
            r#"{"openai-codex":{"type":"oauth"}}"#,
        )
        .unwrap();

        // Fake omp fails on host catalog probe (no PI_CODING_AGENT_DIR) but lists openai-codex inside bundle.
        let fake_omp = bin_dir.join("omp");
        std::fs::write(
            &fake_omp,
            "#!/bin/sh\n\
             if [ -z \"${PI_CODING_AGENT_DIR:-}\" ]; then\n\
               echo 'host catalog broken' >&2\n\
               exit 1\n\
             fi\n\
             printf '%s\\n' '{\"models\":[{\"provider\":\"openai-codex\",\"id\":\"gpt-6-luna\",\"selector\":\"openai-codex/gpt-6-luna\"}]}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();

        unsafe {
            std::env::set_var("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()));
            std::env::set_var("HOME", &home);
            std::env::remove_var("PI_CODING_AGENT_DIR");
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // 1. Host catalog.resolve Err must defer (resolve_model = true), never fail StartFailed.
            let store = Store::new(Harness::Omp, &home, host_omp.clone(), None);
            let catalog = Catalog::default();
            let plan = start(
                &home,
                &config,
                &store,
                &catalog,
                Start {
                    act: Act::New,
                    external_id: None,
                    cwd: base.clone(),
                    folder: turn_dir.clone(),
                    worktree: false,
                    model: Some("openai-codex/gpt-6-luna".into()),
                    thinking: None,
                    reads: Vec::new(),
                    bare: None,
                    session_key: None,
                },
            )
            .await
            .expect("host catalog probe error must defer to exec_launch");

            let mut spec = LaunchSpec::default();
            let mut args = plan.argv[2..].iter().cloned();
            let mut command = Vec::new();
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--turn-dir" => spec.turn_dir = Some(PathBuf::from(args.next().unwrap())),
                    "--omp-pkg" => spec.omp_pkg = Some(PathBuf::from(args.next().unwrap())),
                    "--index" => spec.index = Some(PathBuf::from(args.next().unwrap())),
                    "--fallback-mcp" => {
                        spec.fallback_mcp = Some(PathBuf::from(args.next().unwrap()))
                    }
                    "--session-id" => spec.session_id = Some(args.next().unwrap()),
                    "--session-rel" => spec.session_rel = Some(args.next().unwrap()),
                    "--session-file" => {
                        spec.session_file = Some(PathBuf::from(args.next().unwrap()))
                    }
                    "--requested-model" => spec.requested_model = Some(args.next().unwrap()),
                    "--resolve-model" => spec.resolve_model = true,
                    "--" => {
                        command.extend(args);
                        break;
                    }
                    other => panic!("unexpected launch flag {other}"),
                }
            }
            let binary = PathBuf::from(command.remove(0));
            let mut rest = command;
            assert!(spec.resolve_model, "host catalog Err must set --resolve-model");
            assert_eq!(
                spec.requested_model.as_deref(),
                Some("openai-codex/gpt-6-luna")
            );

            // 2. Inside bundle overlay, omp prefers live openai-codex/gpt-6-luna over cross-provider bundle-proxy/gpt-6-luna.
            prepare_launch(
                Harness::Omp,
                &binary,
                &spec,
                Some(&bundle_omp),
                Some(&home),
                None,
                &mut rest,
            )
            .await
            .unwrap_or_else(|e| panic!("omp prefer_live prepare failed: {}", e.why));
            let pos = rest.iter().position(|a| a == "--model").unwrap();
            assert_eq!(
                rest[pos + 1],
                "openai-codex/gpt-6-luna",
                "omp must prefer authenticated built-in provider over cross-provider models.yml match"
            );
        });

        unsafe {
            match saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
            match saved_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match saved_agent_dir {
                Some(d) => std::env::set_var("PI_CODING_AGENT_DIR", d),
                None => std::env::remove_var("PI_CODING_AGENT_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Bare `omp` `Continue` and `Fork` turns on a workspace transcript route through
    /// `LAUNCH_MODE` with `--session-rel` and `--session-file` so `prepare_launch` rewrites
    /// `--resume` / `--fork` to the exact overlay transcript (or canonical fallback) just like
    /// normal `omp` turns.
    #[cfg(unix)]
    #[test]
    fn bare_omp_continue_and_fork_emit_session_rel_and_resolve_overlay() {
        use std::os::unix::fs::PermissionsExt;

        let _held = crate::setup::tests::ENVIRONMENT
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let saved_path = std::env::var_os("PATH");

        let base = std::env::temp_dir().join(format!(
            "steery-bare-omp-session-rel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let bin_dir = base.join("bin");
        let home = base.join("home");
        let config = base.join("config");
        let host_omp = home.join(".omp/agent");
        let turn_dir = base.join("turn");
        let cwd = base.join("work");
        let ws_sessions = config.join(
            "session-state/00000000-0000-4000-8000-000000000001/.omp/agent/sessions/--tmp-work--",
        );
        let overlay = base.join("bundle-omp");
        for dir in [&bin_dir, &host_omp, &turn_dir, &cwd, &ws_sessions, &overlay] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let fake_omp = bin_dir.join("omp");
        std::fs::write(&fake_omp, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&fake_omp, std::fs::Permissions::from_mode(0o755)).unwrap();
        let ext = config.join("extension/omp-pkg/index.ts");
        std::fs::create_dir_all(ext.parent().unwrap()).unwrap();
        std::fs::write(&ext, "export default () => {};").unwrap();
        let ws_file = ws_sessions.join("2026-12-27T10-00-00-000Z_s1.jsonl");
        std::fs::write(
            &ws_file,
            format!(
                r#"{{"type":"session","version":3,"id":"s1","cwd":{:?},"timestamp":"2026-12-27T10:00:00Z"}}"#,
                cwd.to_str().unwrap()
            ),
        )
        .unwrap();
        let expected_rel = "--tmp-work--/2026-12-27T10-00-00-000Z_s1.jsonl";
        let overlay_file = overlay.join("sessions").join(expected_rel);
        std::fs::create_dir_all(overlay_file.parent().unwrap()).unwrap();
        std::fs::write(&overlay_file, "{}\n").unwrap();

        let prefixed_path = match &saved_path {
            Some(existing) if !existing.is_empty() => {
                let mut joined = bin_dir.as_os_str().to_os_string();
                joined.push(":");
                joined.push(existing);
                joined
            }
            _ => bin_dir.as_os_str().to_os_string(),
        };
        unsafe {
            std::env::set_var("PATH", &prefixed_path);
        }

        let store = Store::new(Harness::Omp, &home, host_omp, None).with_workspaces(&config);
        let catalog = Catalog::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            for (act, flag) in [(Act::Continue, "--resume"), (Act::Fork, "--fork")] {
                let plan = start(
                    &home,
                    &config,
                    &store,
                    &catalog,
                    Start {
                        act,
                        external_id: Some("s1".into()),
                        cwd: cwd.clone(),
                        folder: turn_dir.clone(),
                        worktree: false,
                        model: None,
                        thinking: None,
                        reads: Vec::new(),
                        bare: Some(steery_sdk::wire::harness::Bare {
                            system: "bare system".into(),
                            tools: BareTools::None,
                        }),
                        session_key: None,
                    },
                )
                .await
                .unwrap();
                assert_eq!(plan.argv[1], LAUNCH_MODE);
                let mut spec = LaunchSpec::default();
                let mut args = plan.argv[2..].iter().cloned();
                let mut command = Vec::new();
                while let Some(arg) = args.next() {
                    match arg.as_str() {
                        "--turn-dir" => spec.turn_dir = Some(PathBuf::from(args.next().unwrap())),
                        "--session-rel" => spec.session_rel = Some(args.next().unwrap()),
                        "--session-file" => {
                            spec.session_file = Some(PathBuf::from(args.next().unwrap()))
                        }
                        "--" => {
                            command.extend(args);
                            break;
                        }
                        other => panic!("unexpected bare launch flag {other}"),
                    }
                }
                assert_eq!(spec.session_rel.as_deref(), Some(expected_rel));
                assert_eq!(
                    spec.session_file.as_deref().and_then(|p| p.canonicalize().ok()),
                    ws_file.canonicalize().ok()
                );
                let binary = PathBuf::from(command.remove(0));
                let mut rest = command;
                prepare_launch(
                    Harness::Omp,
                    &binary,
                    &spec,
                    Some(&overlay),
                    Some(&home),
                    None,
                    &mut rest,
                )
                .await
                .unwrap();
                let pos = rest.iter().position(|a| a == flag).unwrap();
                assert_eq!(rest[pos + 1], overlay_file.to_str().unwrap());
            }
        });

        unsafe {
            match saved_path {
                Some(p) => std::env::set_var("PATH", p),
                None => std::env::remove_var("PATH"),
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
