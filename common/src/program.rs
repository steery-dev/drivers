//! The harness's executable: where it is, how the driver starts it for itself, and what
//! release it says it is.

use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// The program protocols the drivers speak, newest first: every version from 26 down to 4.
/// Every runtime Steery supports offers 4 (it came in runtime 7.0.130; the oldest supported
/// is later), so no driver answers an older one. Each driver keeps the version it picked and
/// guards optional fields and methods against older runtimes with the predicates below.
pub const PROTOCOLS: [u32; 23] = [
    26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4,
];

/// The first protocol with needs: `setup/plan`'s `needs` and `needs/give`.
pub const NEEDS: u32 = 5;

/// The first protocol whose `call_ended` says `waited`: the earlier calls whose work a call
/// waited on.
pub const WAITED: u32 = 6;

/// The newest of [`PROTOCOLS`] the runtime `offered`; none where it offered none of them.
pub fn protocol(offered: &[u32]) -> Option<u32> {
    PROTOCOLS
        .into_iter()
        .find(|version| offered.contains(version))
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

/// Whether the protocol `picked` has a model's `runs`: 23 or newer. A driver says none to an
/// older one, whose `Model` rejects the whole list for it.
pub fn model_runs(picked: u32) -> bool {
    picked >= steery_sdk::MODEL_RUNS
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

/// The refusal of an `initialize` that offered none of [`PROTOCOLS`], as a person reads it.
pub fn unspoken() -> String {
    let spoken: Vec<_> = PROTOCOLS.iter().rev().map(u32::to_string).collect();
    format!("this driver speaks protocols {}", spoken.join(", "))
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

/// A line for a person where `name` is installed in more than one place here: the one the
/// driver runs, `used`, and the others, which it never does. The places are each folder on
/// `PATH` and the installer's folder `installed`; one reached through a link to the same
/// file is the same place. None where there is only `used`.
pub fn others_note(
    label: &str,
    name: &str,
    installed: Option<&Path>,
    used: &Path,
) -> Option<String> {
    let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    let mut others: Vec<PathBuf> = Vec::new();
    let folders = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .chain(installed.map(Path::to_path_buf));
    for folder in folders {
        let Some(found) = executable(folder.join(name)) else {
            continue;
        };
        if !same(&found, used) && !others.iter().any(|other| same(other, &found)) {
            others.push(found);
        }
    }
    if others.is_empty() {
        return None;
    }
    let others: Vec<String> = others
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    Some(format!(
        "{label} is installed in more than one place here. Steery runs {}: the first on PATH, \
         else the one in its installer's folder. Steery never runs {}.",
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
    Ok(Answer {
        code: output.status.code(),
        stdout: output.stdout,
        said: String::from_utf8_lossy(&output.stderr)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned(),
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
    fn picks_newest_supported_protocol_through_25() {
        assert_eq!(protocol(&[25]), Some(25));
        assert_eq!(protocol(&[4, 14, 22, 25]), Some(25));
        assert_eq!(protocol(&[4, 14, 22, 23]), Some(23));
        assert_eq!(protocol(&[4, 14, 15, 16]), Some(16));
        assert_eq!(protocol(&[4, 14]), Some(14));
        assert_eq!(protocol(&[3]), None);
        assert!(bare(16) && !bare(15));
        assert!(words(17) && !words(16));
        assert!(signed_in_at(18) && !signed_in_at(17));
        assert!(call_error(19) && !call_error(18));
        assert!(track_external(20) && !track_external(19));
        assert!(should_track_external(19, false));
        assert!(!should_track_external(20, false));
        assert!(should_track_external(20, true));
        assert!(quota(22) && !quota(21));
        assert!(model_runs(23) && !model_runs(22));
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
