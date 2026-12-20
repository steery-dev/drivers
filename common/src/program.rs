//! The harness's executable: where it is, how the driver starts it for itself, and what
//! release it says it is.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use steery_sdk::start::{Command, Stdio};

/// How long a probe — `--version` — has to answer before nothing is claimed of it.
pub const PROBE: Duration = Duration::from_secs(5);

/// The first executable named `name` on `PATH`.
pub fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|dir| executable(dir.join(name)))
}

/// `path`, where it is an executable file.
pub fn executable(path: PathBuf) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(&path)
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .then_some(path)
}

/// Every copy of the executable `name` here, in the order a tie between their releases
/// goes: each folder on `PATH`, then `installed`, the folder the harness's own installer
/// writes it to, which a shell that has not read its profile since may not have on `PATH`.
/// A copy reached through a link to a file already listed is that copy.
pub fn copies(name: &str, installed: Option<&Path>) -> Vec<PathBuf> {
    let folders = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(installed.map(Path::to_path_buf));
    let mut copies: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for folder in folders {
        let Some(copy) = executable(folder.join(name)) else {
            continue;
        };
        let file = copy.canonicalize().ok();
        let listed = copies.iter().any(|(seen, seen_file)| match (seen_file, &file) {
            (Some(seen_file), Some(file)) => seen_file == file,
            _ => *seen == copy,
        });
        if !listed {
            copies.push((copy, file));
        }
    }
    copies.into_iter().map(|(copy, _)| copy).collect()
}

/// The copy of `name` that Steery runs: the newest release among its [`copies`], so a copy
/// that a person updated runs even where an older one comes first on `PATH`. A copy whose
/// `--version` names no release ranks below each one that names one; a tie goes to the
/// first in [`copies`]' order. A lone copy is never asked its release.
pub fn newest(name: &str, installed: Option<&Path>) -> Option<PathBuf> {
    let copies = copies(name, installed);
    if copies.len() < 2 {
        return copies.into_iter().next();
    }
    copies
        .into_iter()
        .enumerate()
        .max_by_key(|(order, copy)| (release_of(copy), std::cmp::Reverse(*order)))
        .map(|(_, copy)| copy)
}

/// The file a copy is, through any link: an update that replaces the file, or moves the
/// link to another, changes it.
type Stamp = (u64, u64, u64, SystemTime);

fn stamp(copy: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(copy).ok()?;
    Some((meta.dev(), meta.ino(), meta.len(), meta.modified().ok()?))
}

type Release = (u64, u64, u64);

/// Each copy's release as its `--version` said it, with the file the copy was then.
type Releases = HashMap<PathBuf, (Stamp, Option<Release>)>;

static RELEASES: LazyLock<Mutex<Releases>> = LazyLock::new(Mutex::default);

/// `copy`'s release: the one its `--version` said while it was the same file, else asked
/// again ([`version`]) on a thread and a runtime of its own, so a caller on a runtime's
/// thread, or on none, only waits for it.
fn release_of(copy: &Path) -> Option<Release> {
    let stamp = stamp(copy)?;
    let known = RELEASES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(copy)
        .filter(|(then, _)| *then == stamp)
        .map(|(_, release)| *release);
    if let Some(release) = known {
        return release;
    }
    let release = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?
                    .block_on(version(copy))
                    .as_deref()
                    .and_then(release_within)
            })
            .join()
            .ok()
            .flatten()
    });
    RELEASES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(copy.to_owned(), (stamp, release));
    release
}

/// The first protocol with needs: `setup/plan`'s `needs` and `needs/give`.
pub const NEEDS: u32 = 5;

/// The first protocol whose `call_ended` says `waited`: the earlier calls whose work a call
/// waited on.
pub const WAITED: u32 = 6;

/// The oldest Steery runtime release these drivers require, from `runtime-minimum` at the
/// repository root so release manifests and driver launch checks share one source of truth.
const RUNTIME_MINIMUM: &str = include_str!("../../runtime-minimum");

/// The trimmed `major.minor.patch` floor from `runtime-minimum`.
pub fn runtime_minimum() -> &'static str {
    RUNTIME_MINIMUM.trim()
}

/// Why `runtime` (from `initialize`'s `runtime.release`) is too old for these drivers;
/// `None` when it meets [`runtime_minimum`] or is a development build (`0.x` or `+dev.`).
pub fn runtime_mismatch(runtime: &str) -> Option<String> {
    let minimum = runtime_minimum();
    if runtime.contains("+dev.") {
        return None;
    }
    let current = release_within(runtime)?;
    if current.0 == 0 {
        return None;
    }
    let required = release_within(minimum)?;
    (current < required).then(|| {
        format!(
            "Steery runtime {runtime} is older than {minimum}, which this driver requires for \
             the private CLI socket and workspace history; update Steery first"
        )
    })
}

/// Whether the protocol `picked` has `start`'s `bare`: 16 or newer. A driver says
/// `bare: true` in `initialize` only then; the runtime sends an older one no `bare`.
pub fn bare(picked: u32) -> bool {
    picked >= steery_sdk::BARE
}

/// Whether the protocol `picked` has `bare.tools` and `harness.bare_tools`: 26 or newer.
pub fn bare_tools(picked: u32) -> bool {
    picked >= steery_sdk::BARE_TOOLS
}

/// Whether the protocol `picked` has Steery's words fitted to the harness: 17 or newer. A
/// driver says none of 17's fields to an older one; the runtime sends it none.
pub fn words(picked: u32) -> bool {
    picked >= steery_sdk::WORDS
}

/// Whether the protocol `picked` has `models`' `signed_in_at`: 18 or newer. A driver says
/// none to an older one, whose `Models` rejects the whole list for it.
pub fn signed_in_at(picked: u32) -> bool {
    picked >= steery_sdk::SIGNED_IN_AT
}

/// Whether the protocol `picked` has `call_ended`'s `error`: 19 or newer. A driver says
/// none to an older one, whose `call_ended` rejects the field.
pub fn call_error(picked: u32) -> bool {
    picked >= steery_sdk::CALL_ERROR
}

/// Whether the protocol `picked` has `quota`: 22 or newer. A driver answers it to no older
/// pick, and the runtime does not ask it.
pub fn quota(picked: u32) -> bool {
    picked >= steery_sdk::QUOTA
}

/// Whether the protocol `picked` has `capacity` in place of `models` and `quota`, outcomes,
/// and the methods a driver declares: 27 or newer.
pub fn capacity(picked: u32) -> bool {
    picked >= steery_sdk::CAPACITY
}

/// Whether the protocol `picked` has `setup/plan`'s `track_external`: 20 or newer.
pub fn track_external(picked: u32) -> bool {
    picked >= steery_sdk::TRACK_EXTERNAL
}

/// Whether `setup/plan` writes global entries that reach sessions started outside Steery:
/// always on protocols older than 20 (which do not send `track_external`), and on 20 or
/// newer only where `track_external` is true.
pub fn should_track_external(picked: u32, flag: bool) -> bool {
    !track_external(picked) || flag
}

/// Whether the person asked to give the need `id` again: the protocol `picked` is 15 or
/// newer, and `ask` of `setup/plan` names the need. The runtime sends no `ask` to an older
/// protocol; a driver ignores one it was given.
pub fn asks(picked: u32, ask: &[String], id: &str) -> bool {
    picked >= steery_sdk::ASK && ask.iter().any(|asked| asked == id)
}

/// Why the programs `names` are not all on `PATH`, as a line a person reads (`["sh",
/// "curl"]` with `curl` missing: "needs `sh` and `curl` on PATH: `curl` is not there"); none
/// where each is.
pub fn lacks(names: &[&str]) -> Option<String> {
    let missing: Vec<String> = names
        .iter()
        .filter(|name| on_path(name).is_none())
        .map(|name| format!("`{name}`"))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let all: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
    Some(format!(
        "needs {} on PATH: {} {} not there",
        all.join(" and "),
        missing.join(" and "),
        if missing.len() == 1 { "is" } else { "are" }
    ))
}

/// A line for a person where `name` is installed in more than one place here ([`copies`]):
/// the one the driver runs, `used`, and the others, which it does not run while `used` is
/// the newest. None where there is only `used`.
pub fn others_note(
    label: &str,
    name: &str,
    installed: Option<&Path>,
    used: &Path,
) -> Option<String> {
    let used_file = used.canonicalize().ok();
    let others: Vec<String> = copies(name, installed)
        .into_iter()
        .filter(|copy| match (copy.canonicalize().ok(), &used_file) {
            (Some(file), Some(used_file)) => file != *used_file,
            _ => copy != used,
        })
        .map(|copy| copy.display().to_string())
        .collect();
    if others.is_empty() {
        return None;
    }
    Some(format!(
        "{label} is installed in more than one place here. Steery runs {}, the newest. \
         Steery does not run {}.",
        used.display(),
        others.join(", ")
    ))
}

/// `binary`, started by the driver for something that writes no conversation: a release,
/// a model catalog, a listing, a stop. `STEERY_STARTED` says so to Steery's plugin, which
/// then stays out (PROTOCOL.md §3.3). It reads nothing, its errors go nowhere, and it is
/// killed once its handle is dropped, so a probe given up on never outlives it. It starts
/// through `steery_sdk::start`, so it gets only its own pipes, never one that another start
/// of the driver made at the same moment.
pub fn helper(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .env("STEERY_STARTED", format!("{}:nothing", std::process::id()))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

/// [`helper`] for a sign-in on a terminal of the driver's ([`crate::login::Login`]). That
/// terminal must become the sign-in's controlling terminal, which `posix_spawn` cannot give,
/// so it starts as Rust's own start does, with `login_tty` after the fork. It runs only while
/// its person signs in.
pub fn terminal_helper(binary: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(binary);
    command
        .env("STEERY_STARTED", format!("{}:nothing", std::process::id()))
        .kill_on_drop(true);
    command
}

/// The first line `binary --version` prints, or none where it failed or did not answer
/// within [`PROBE`]; one that hangs is killed then.
pub async fn version(binary: &Path) -> Option<String> {
    let output = tokio::time::timeout(
        PROBE,
        helper(binary)
            .arg("--version")
            .stdout(Stdio::piped())
            .output_async(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// What a probe printed and how it ended.
pub struct Answer {
    /// The exit code; none where a signal ended it.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    /// The first line standard error holds, trimmed; empty where it holds none.
    pub said: String,
    /// All that standard error holds.
    pub stderr: String,
}

/// `command` (a [`helper`], its arguments given) run to its end within [`PROBE`], its
/// standard output and error read. Why it gave no answer, in a few words, where it did not
/// start or did not end in time, in which case it is killed.
pub async fn ask(command: Command) -> Result<Answer, String> {
    ask_within(command, PROBE).await
}

/// Like [`ask`], for a command that may take up to `within`: one that asks a service over the
/// network, such as a usage report.
pub async fn ask_within(mut command: Command, within: Duration) -> Result<Answer, String> {
    let output = tokio::time::timeout(
        within,
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output_async(),
    )
    .await
    .map_err(|_| format!("did not answer within {} s", within.as_secs()))?
    .map_err(|error| format!("did not start: {error}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    Ok(Answer {
        code: output.status.code(),
        stdout: output.stdout,
        said: stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned(),
        stderr,
    })
}

/// The first `major.minor.patch` a text names: `2.1.0 (Claude Code)`, `omp/18.4.12+abc`,
/// `codex-cli 0.162.0` and `v22.19.0` each name one.
pub fn release_within(text: &str) -> Option<(u64, u64, u64)> {
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .find_map(|word| {
            let mut parts = word.trim_matches('.').split('.');
            let release = (
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
            );
            parts.next().is_none().then_some(release)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_the_first_three_numbers_a_text_names() {
        assert_eq!(release_within("2.1.0 (Claude Code)"), Some((2, 1, 0)));
        assert_eq!(release_within("omp/18.4.12+abc"), Some((18, 4, 12)));
        assert_eq!(release_within("codex-cli 0.162.0"), Some((0, 162, 0)));
        assert_eq!(release_within("v22.19.0"), Some((22, 19, 0)));
        assert_eq!(release_within("1.2 then 3.4.5"), Some((3, 4, 5)));
        assert_eq!(release_within("1.2.3.4"), None);
        assert_eq!(release_within("none"), None);
    }

    #[test]
    fn an_ask_counts_only_from_protocol_15() {
        let ask = ["sign-in".to_owned()];
        assert!(asks(15, &ask, "sign-in"));
        assert!(!asks(14, &ask, "sign-in"));
        assert!(!asks(15, &ask, "other"));
        assert!(!asks(15, &[], "sign-in"));
    }

    /// A probe that never answers is given up on within [`PROBE`] and killed then: a
    /// `--version` that hangs never holds the driver.
    #[tokio::test]
    async fn a_probe_that_hangs_is_given_up_on_and_killed() {
        let folder =
            std::env::temp_dir().join(format!("steery-common-probe-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let pid = folder.join("pid");
        let script = folder.join("hangs");
        let written = folder.join("hangs.tmp");
        std::fs::write(
            &written,
            format!("#!/bin/sh\necho $$ > {}\nexec sleep 60\n", pid.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&written, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&written, &script).unwrap();
        let began = std::time::Instant::now();
        assert_eq!(version(&script).await, None);
        let took = began.elapsed();
        assert!(
            took >= PROBE && took < PROBE + Duration::from_secs(3),
            "{took:?}"
        );
        let pid = std::fs::read_to_string(&pid).unwrap();
        // Gone, or a zombie nobody has reaped yet: either way it runs no more.
        let alive = || {
            std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", pid.trim()])
                .output()
                .is_ok_and(|ps| {
                    let stat = String::from_utf8_lossy(&ps.stdout);
                    !stat.trim().is_empty() && !stat.trim().starts_with('Z')
                })
        };
        for _ in 0..50 {
            if !alive() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive(), "the probe was killed");
        let _ = std::fs::remove_dir_all(&folder);
    }
}
