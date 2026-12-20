//! The harness's executable: where it is, how the driver starts it for itself, and what
//! release it says it is.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use steery_sdk::start::{Command, Stdio};

/// How long a probe — `--version` — has to answer before nothing is claimed of it.
pub const PROBE: Duration = Duration::from_secs(5);

/// How long a failed `--version` probe is remembered before the first retry, so a broken or
/// hanging copy does not stall rapid calls while a transient failure recovers on its own.
pub const PROBE_RETRY: Duration = Duration::from_secs(2);

/// Upper bound on the retry delay when a copy keeps failing `--version` probes.
const PROBE_RETRY_MAX: Duration = Duration::from_secs(60);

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

enum ProbeState {
    Probing,
    Verified(Release),
    Failed { retry_at: Instant, failures: u32 },
}

struct ReleaseCache {
    state: Mutex<HashMap<Stamp, ProbeState>>,
    ready: Condvar,
    retry_base: Duration,
    retry_max: Duration,
}

impl ReleaseCache {
    fn new(retry_base: Duration, retry_max: Duration) -> Self {
        Self {
            state: Mutex::default(),
            ready: Condvar::new(),
            retry_base,
            retry_max,
        }
    }

    fn retry_delay(&self, failures: u32) -> Duration {
        let factor = 1u32 << failures.saturating_sub(1).min(30);
        self.retry_base.saturating_mul(factor).min(self.retry_max)
    }

    fn get_or_probe(
        &self,
        stamp: Stamp,
        probe: impl FnOnce() -> Option<Release>,
    ) -> Option<Release> {
        let mut map = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let prior_failures = loop {
            match map.get(&stamp) {
                Some(ProbeState::Verified(release)) => return Some(*release),
                Some(ProbeState::Failed { retry_at, .. }) if Instant::now() < *retry_at => {
                    return None;
                }
                Some(ProbeState::Failed { failures, .. }) => break *failures,
                Some(ProbeState::Probing) => {
                    map = self
                        .ready
                        .wait(map)
                        .unwrap_or_else(PoisonError::into_inner);
                    match map.get(&stamp) {
                        Some(ProbeState::Probing) => continue,
                        Some(ProbeState::Verified(release)) => return Some(*release),
                        Some(ProbeState::Failed { .. }) => return None,
                        None => continue,
                    }
                }
                None => break 0,
            }
        };
        map.insert(stamp, ProbeState::Probing);
        drop(map);

        let mut guard = ProbeGuard {
            cache: self,
            stamp,
            prior_failures,
            finished: false,
        };
        let release = probe();
        guard.finish(release);
        release
    }
}

struct ProbeGuard<'a> {
    cache: &'a ReleaseCache,
    stamp: Stamp,
    prior_failures: u32,
    finished: bool,
}

impl ProbeGuard<'_> {
    fn finish(&mut self, release: Option<Release>) {
        self.finished = true;
        let next = match release {
            Some(release) => ProbeState::Verified(release),
            None => {
                let failures = self.prior_failures.saturating_add(1);
                ProbeState::Failed {
                    retry_at: Instant::now() + self.cache.retry_delay(failures),
                    failures,
                }
            }
        };
        self.cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.stamp, next);
        self.cache.ready.notify_all();
    }
}

impl Drop for ProbeGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut map = self
            .cache
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if matches!(map.get(&self.stamp), Some(ProbeState::Probing)) {
            map.remove(&self.stamp);
        }
        self.cache.ready.notify_all();
    }
}

static RELEASES: LazyLock<ReleaseCache> =
    LazyLock::new(|| ReleaseCache::new(PROBE_RETRY, PROBE_RETRY_MAX));

fn probe_release(copy: &Path) -> Option<Release> {
    std::thread::scope(|scope| {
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
    })
}

/// `copy`'s release: cached by file identity once `--version` names a release; a failed
/// probe expires after a short bounded retry delay and concurrent probes for the same file
/// coalesce onto one `--version` run on a thread and runtime of its own.
fn release_of(copy: &Path) -> Option<Release> {
    let stamp = stamp(copy)?;
    RELEASES.get_or_probe(stamp, || probe_release(copy))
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

    #[test]
    fn release_cache_coalesces_retries_backs_off_and_recovers() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = Arc::new(ReleaseCache::new(
            Duration::from_millis(40),
            Duration::from_millis(160),
        ));
        assert_eq!(cache.retry_delay(1), Duration::from_millis(40));
        assert_eq!(cache.retry_delay(2), Duration::from_millis(80));
        assert_eq!(cache.retry_delay(3), Duration::from_millis(160));
        assert_eq!(cache.retry_delay(10), Duration::from_millis(160));

        let now = SystemTime::UNIX_EPOCH;
        let transient = (1, 10, 100, now);
        let probes = Arc::new(AtomicUsize::new(0));

        // Four concurrent callers on a failing probe coalesce onto one execution.
        let results: Vec<Option<Release>> = std::thread::scope(|scope| {
            (0..4)
                .map(|_| {
                    let cache = Arc::clone(&cache);
                    let probes = Arc::clone(&probes);
                    scope.spawn(move || {
                        cache.get_or_probe(transient, || {
                            probes.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(25));
                            None
                        })
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        assert_eq!(results, vec![None; 4]);
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // Within the retry window, another call reuses the negative cache without probing.
        assert_eq!(
            cache.get_or_probe(transient, || {
                probes.fetch_add(1, Ordering::SeqCst);
                Some((2, 1, 300))
            }),
            None
        );
        assert_eq!(probes.load(Ordering::SeqCst), 1);

        // A replaced file (different identity) probes immediately without waiting on backoff.
        let replaced = (1, 11, 100, now);
        assert_eq!(
            cache.get_or_probe(replaced, || Some((2, 1, 400))),
            Some((2, 1, 400))
        );

        // Once the retry delay expires, concurrent callers coalesce onto one recovery probe,
        // and the verified release stays cached for that file identity.
        std::thread::sleep(Duration::from_millis(50));
        let recovered: Vec<Option<Release>> = std::thread::scope(|scope| {
            (0..4)
                .map(|_| {
                    let cache = Arc::clone(&cache);
                    let probes = Arc::clone(&probes);
                    scope.spawn(move || {
                        cache.get_or_probe(transient, || {
                            probes.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(25));
                            Some((2, 1, 300))
                        })
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        assert_eq!(recovered, vec![Some((2, 1, 300)); 4]);
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(
            cache.get_or_probe(transient, || {
                probes.fetch_add(1, Ordering::SeqCst);
                Some((9, 9, 9))
            }),
            Some((2, 1, 300))
        );
        assert_eq!(probes.load(Ordering::SeqCst), 2);

        // A panicking probe clears `Probing` so waiters wake and finish cleanly.
        let panicking = (1, 12, 100, now);
        let (tx, rx) = std::sync::mpsc::channel();
        let recovered_after_panic = std::thread::scope(|scope| {
            let cache_a = Arc::clone(&cache);
            let h1 = scope.spawn(move || {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cache_a.get_or_probe(panicking, || {
                        tx.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(20));
                        panic!("simulated probe panic");
                    })
                }));
            });
            rx.recv().unwrap();
            let cache_b = Arc::clone(&cache);
            let h2 = scope.spawn(move || cache_b.get_or_probe(panicking, || Some((3, 0, 0))));
            h1.join().unwrap();
            h2.join().unwrap()
        });
        assert_eq!(recovered_after_panic, Some((3, 0, 0)));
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
