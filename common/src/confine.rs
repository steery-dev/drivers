//! Shared identifier validation and symlink-free path confinement for driver stores.
//!
//! Drivers read and write files inside harness state roots (transcripts, SQLite databases,
//! staged MCP descriptors, turn marks, and liveness locks). These helpers ensure an untrusted
//! session or conversation identifier cannot escape its root or inject CLI flags, and that
//! file opens never follow symlinks or open non-regular files (such as FIFOs or devices).

use std::fs::{File, OpenOptions};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use crate::quiet::Stamp;

/// Maximum byte length of a validated single-segment driver identifier.
pub const MAX_ID_LEN: usize = 128;

/// A validated single-segment conversation or session identifier.
///
/// Rejects empty strings, leading dots or dashes, path separators, traversal segments,
/// control characters, and overly long inputs so callers cannot escape a store root or
/// inject CLI flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SafeId<'a>(&'a str);

impl<'a> SafeId<'a> {
    pub fn parse(id: &'a str) -> Option<Self> {
        let bytes = id.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_ID_LEN {
            return None;
        }
        if !bytes[0].is_ascii_alphanumeric() {
            return None;
        }
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
        Some(Self(id))
    }

    pub fn as_str(self) -> &'a str {
        self.0
    }
}

/// Validate `id` as a single safe identifier segment, returning it unchanged if valid.
pub fn safe_id(id: &str) -> Option<&str> {
    SafeId::parse(id).map(SafeId::as_str)
}

/// Expected file type of the final segment checked by [`confined_path`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafKind {
    File,
    Dir,
}

/// Whether `seg` is a single normal path component with no traversal, separators, or NUL bytes.
pub fn is_single_normal_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('/')
        && !seg.contains('\\')
        && !seg.contains('\0')
}

/// Canonicalize `path` when possible, falling back to `path` unchanged if it does not exist yet.
pub fn canonical_or_self(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Resolve Steery's `session-state` root from `STEERY_CONFIG_DIR` or `X_STEERY_RUNTIME_DIR`.
///
/// Isolated turns mount per-workspace harness state directories and files as top-level symlinks
/// under `<run>/home/...` pointing into `<config>/session-state/<workspace>/...`
/// (`steery-bundles::overlay::link_turn_session_state`). Re-anchoring at segment 0 preserves
/// strict zero-symlink confinement everywhere beneath the mounted state entry while allowing
/// Steery's own workspace-isolated overlays to function.
fn trusted_session_state_roots() -> Option<(PathBuf, PathBuf)> {
    let raw = std::env::var_os("STEERY_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("X_STEERY_RUNTIME_DIR").filter(|v| !v.is_empty()))?;
    let state_raw = PathBuf::from(raw).join("session-state");
    let meta = std::fs::symlink_metadata(&state_raw).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    let state_canon = state_raw.canonicalize().ok()?;
    Some((state_raw, state_canon))
}

/// If `link_path` is a top-level symlink created by Steery's turn overlay pointing strictly into
/// `<config>/session-state/<workspace>/...` with zero traversal or intermediate symlinks and
/// matching owner and file type, return its canonical non-symlink target path.
fn trusted_overlay_state_target(link_path: &Path, expected: LeafKind) -> Option<PathBuf> {
    let (state_raw, state_canon) = trusted_session_state_roots()?;
    let link_target = std::fs::read_link(link_path).ok()?;
    if !link_target.is_absolute() {
        return None;
    }
    let rel = link_target
        .strip_prefix(&state_raw)
        .or_else(|_| link_target.strip_prefix(&state_canon))
        .ok()?;
    let mut segs = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => segs.push(seg),
            _ => return None,
        }
    }
    // Must target an entry beneath `<session-state>/<workspace>/...`, never the root itself.
    if segs.len() < 2 {
        return None;
    }
    let last = segs.len() - 1;
    let mut cur = state_canon.clone();
    let mut leaf_meta = None;
    for (i, seg) in segs.iter().enumerate() {
        cur.push(seg);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return None;
        }
        if i < last {
            if !ft.is_dir() {
                return None;
            }
        } else {
            match expected {
                LeafKind::Dir if !ft.is_dir() => return None,
                LeafKind::File if !ft.is_file() => return None,
                _ => {}
            }
            leaf_meta = Some(meta);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let root_meta = std::fs::symlink_metadata(&state_canon).ok()?;
        if root_meta.uid() != leaf_meta?.uid() {
            return None;
        }
    }
    let canon = cur.canonicalize().ok()?;
    if !canon.starts_with(&state_canon) {
        return None;
    }
    Some(canon)
}

/// Build `root/<segments...>` ensuring every segment is a single normal path component and
/// no existing component strictly below `root` is a symlink or has an unexpected file type,
/// except a top-level Steery turn-overlay symlink pointing strictly inside
/// `<config>/session-state/<workspace>/...` (which re-anchors confinement to that canonical
/// state entry). When `must_exist` is true, every component must exist and the canonical leaf
/// must stay inside the confined base.
pub fn confined_path(
    root: &Path,
    segments: &[&str],
    leaf: LeafKind,
    must_exist: bool,
) -> Option<PathBuf> {
    let mut base = canonical_or_self(root);
    if must_exist && !std::fs::metadata(&base).ok()?.is_dir() {
        return None;
    }
    let last = segments.len().checked_sub(1)?;
    let mut cur = base.clone();
    let mut missing = false;
    for (i, seg) in segments.iter().enumerate() {
        if !is_single_normal_segment(seg) {
            return None;
        }
        cur.push(seg);
        if missing {
            continue;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let ft = meta.file_type();
                if ft.is_symlink() {
                    if i == 0 {
                        let expected = if i < last { LeafKind::Dir } else { leaf };
                        let target = trusted_overlay_state_target(&cur, expected)?;
                        base = target.clone();
                        cur = target;
                        continue;
                    }
                    return None;
                }
                if i < last {
                    if !ft.is_dir() {
                        return None;
                    }
                } else {
                    match leaf {
                        LeafKind::File if !ft.is_file() => return None,
                        LeafKind::Dir if !ft.is_dir() => return None,
                        _ => {}
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if must_exist {
                    return None;
                }
                missing = true;
            }
            Err(_) => return None,
        }
    }
    if must_exist {
        let canon = cur.canonicalize().ok()?;
        if !canon.starts_with(&base) {
            return None;
        }
        return Some(canon);
    }
    Some(cur)
}

/// Resolve an existing regular non-symlink file strictly below `root`.
pub fn confined_existing_file(root: &Path, segments: &[&str]) -> Option<PathBuf> {
    confined_path(root, segments, LeafKind::File, true)
}

/// Resolve an existing non-symlink directory strictly below `root`.
pub fn confined_existing_dir(root: &Path, segments: &[&str]) -> Option<PathBuf> {
    confined_path(root, segments, LeafKind::Dir, true)
}

/// Whether `path` exists as a regular non-symlink file.
pub fn is_regular_non_symlink(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

/// [`Stamp`] of an existing regular non-symlink file.
pub fn stamp_regular(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_file().then(|| Stamp::of(&meta))?
}

/// [`Stamp`] of an existing non-symlink directory.
pub fn stamp_dir_non_symlink(path: &Path) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    meta.file_type().is_dir().then(|| Stamp::of(&meta))?
}

/// Open `path` read-only without following a final symlink, verifying it is a regular file.
pub fn open_regular_ro(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    {
        if !is_regular_non_symlink(path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing non-regular or symlink file {}", path.display()),
            ));
        }
    }
    let file = opts.open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-regular file {}", path.display()),
        ));
    }
    Ok(file)
}

/// Read the bytes of a regular non-symlink file via [`open_regular_ro`], optionally enforcing
/// a maximum byte count without loading unbounded input into memory.
pub fn read_regular_bytes(path: &Path, max_bytes: Option<u64>) -> io::Result<Vec<u8>> {
    let file = open_regular_ro(path)?;
    let len = file.metadata()?.len();
    if let Some(limit) = max_bytes {
        if len > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} exceeds {limit} bytes", path.display()),
            ));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} exceeds {limit} bytes", path.display()),
            ));
        }
        return Ok(bytes);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    let mut file = file;
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Read a regular non-symlink UTF-8 file via [`read_regular_bytes`].
pub fn read_regular_to_string(path: &Path, max_bytes: Option<u64>) -> io::Result<String> {
    let bytes = read_regular_bytes(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Create `root/<segments...>` component-by-component without traversing or creating through
/// symlinks (except a top-level Steery turn-overlay symlink pointing strictly inside
/// `<config>/session-state/<workspace>/...`, which re-anchors confinement to that canonical
/// state directory), returning the canonical directory path confined under the active base.
pub fn ensure_confined_dir(root: &Path, segments: &[&str]) -> io::Result<PathBuf> {
    std::fs::create_dir_all(root)?;
    let mut base = canonical_or_self(root);
    let mut cur = base.clone();
    for (i, seg) in segments.iter().enumerate() {
        if !is_single_normal_segment(seg) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid confined directory segment `{seg}`"),
            ));
        }
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                let ft = meta.file_type();
                if i == 0 && ft.is_symlink() {
                    if let Some(target) = trusted_overlay_state_target(&cur, LeafKind::Dir) {
                        base = target.clone();
                        cur = target;
                        continue;
                    }
                }
                if !ft.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("refusing symlink or non-directory {}", cur.display()),
                    ));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                match std::fs::create_dir(&cur) {
                    Ok(()) => {}
                    Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                        let ft = std::fs::symlink_metadata(&cur)?.file_type();
                        if i == 0 && ft.is_symlink() {
                            if let Some(target) =
                                trusted_overlay_state_target(&cur, LeafKind::Dir)
                            {
                                base = target.clone();
                                cur = target;
                                continue;
                            }
                        }
                        if !ft.is_dir() {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("refusing symlink or non-directory {}", cur.display()),
                            ));
                        }
                    }
                    Err(create_err) => return Err(create_err),
                }
            }
            Err(err) => return Err(err),
        }
    }
    let canon = cur.canonicalize()?;
    if !canon.starts_with(&base) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("confined directory escaped root: {}", canon.display()),
        ));
    }
    Ok(canon)
}

/// Open or create `dir/<filename>` for writing without following symlinks, verifying that
/// `filename` is a single normal segment and the opened target is a regular file.
pub fn open_confined_write(dir: &Path, filename: &str) -> io::Result<File> {
    if !is_single_normal_segment(filename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid confined filename `{filename}`"),
        ));
    }
    let target = dir.join(filename);
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(not(unix))]
    {
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && !meta.file_type().is_file()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing symlink or non-regular file {}", target.display()),
            ));
        }
    }
    let file = opts.open(&target)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-regular file {}", target.display()),
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_id_accepts_valid_and_rejects_traversal_and_flags() {
        assert_eq!(safe_id("488d4dbe-87e4-4026-aa02-5905bc8790fb"), Some("488d4dbe-87e4-4026-aa02-5905bc8790fb"));
        assert_eq!(safe_id("session_1-abc"), Some("session_1-abc"));
        for bad in [
            "",
            ".",
            "..",
            "../escape",
            "a/b",
            "a\\b",
            "-flag",
            ".hidden",
            "bad id",
            "bad\0id",
            &"a".repeat(MAX_ID_LEN + 1),
        ] {
            assert_eq!(safe_id(bad), None, "must reject `{bad}`");
        }
    }

    #[cfg(unix)]
    #[test]
    fn confined_helpers_reject_symlinks_and_escape() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!("steery-confine-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let secret = outside.join("secret.txt");
        std::fs::write(&secret, b"secret").unwrap();

        // Confined directory creation & regular write succeed.
        let sub = ensure_confined_dir(&root, &["steery", "started"]).unwrap();
        assert!(sub.starts_with(canonical_or_self(&root)));
        let _ = open_confined_write(&sub, "ses-1").unwrap();
        let file = confined_existing_file(&root, &["steery", "started", "ses-1"]).unwrap();
        assert!(open_regular_ro(&file).is_ok());

        // Symlinked file inside confined dir is rejected for read and write.
        let link_file = sub.join("link-file");
        symlink(&secret, &link_file).unwrap();
        assert!(confined_existing_file(&root, &["steery", "started", "link-file"]).is_none());
        assert!(open_regular_ro(&link_file).is_err());
        assert!(open_confined_write(&sub, "link-file").is_err());

        // Symlinked intermediate directory is rejected for lookup and ensure_confined_dir.
        let link_dir = root.join("link-dir");
        symlink(&outside, &link_dir).unwrap();
        assert!(confined_existing_dir(&root, &["link-dir"]).is_none());
        assert!(confined_existing_file(&root, &["link-dir", "secret.txt"]).is_none());
        assert!(ensure_confined_dir(&root, &["link-dir", "child"]).is_err());

        // Bounded regular read rejects oversized files.
        let big = root.join("big.txt");
        std::fs::write(&big, vec![b'x'; 64]).unwrap();
        assert_eq!(read_regular_bytes(&big, Some(64)).unwrap().len(), 64);
        assert!(read_regular_bytes(&big, Some(63)).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn confined_helpers_allow_trusted_session_state_overlay_symlinks_only() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "steery-confine-overlay-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let config_dir = base.join("config");
        let state_harness = config_dir
            .join("session-state")
            .join("01a10ff4-65e3-78a3-b20e-2d1b836a497c")
            .join(".gemini")
            .join("antigravity-cli");
        let state_steery = state_harness.join("steery");
        let state_brain = state_harness.join("brain");
        let state_history = state_harness.join("history.jsonl");
        let outside = base.join("outside");
        let overlay_root = base.join("run").join("home").join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&state_steery).unwrap();
        std::fs::create_dir_all(state_brain.join("conv-1")).unwrap();
        std::fs::write(state_brain.join("conv-1").join("log.jsonl"), b"{}\n").unwrap();
        std::fs::write(&state_history, b"{\"id\":\"conv-1\"}\n").unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
        std::fs::create_dir_all(&overlay_root).unwrap();

        // Top-level overlay symlinks created by Steery's turn overlay.
        symlink(&state_steery, overlay_root.join("steery")).unwrap();
        symlink(&state_brain, overlay_root.join("brain")).unwrap();
        symlink(&state_history, overlay_root.join("history.jsonl")).unwrap();
        // Malicious symlinks: direct outside, traversal through session-state, and nested symlink
        // inside session-state.
        symlink(&outside, overlay_root.join("escape-outside")).unwrap();
        symlink(
            config_dir.join("session-state").join("..").join("outside"),
            overlay_root.join("escape-dotdot"),
        )
        .unwrap();
        symlink(&outside, state_steery.join("nested-escape")).unwrap();

        let prev_cfg = std::env::var_os("STEERY_CONFIG_DIR");
        let prev_rt = std::env::var_os("X_STEERY_RUNTIME_DIR");
        // SAFETY: unit test mutates process env solely for this test case and restores it.
        unsafe {
            std::env::set_var("STEERY_CONFIG_DIR", &config_dir);
            std::env::remove_var("X_STEERY_RUNTIME_DIR");
        }

        // Trusted top-level directory overlay succeeds for ensure_confined_dir + writes + reads.
        let driven = ensure_confined_dir(&overlay_root, &["steery", "driven"]).unwrap();
        assert_eq!(driven, state_steery.join("driven").canonicalize().unwrap());
        let _ = open_confined_write(&driven, "conv-1").unwrap();
        let driven_file =
            confined_existing_file(&overlay_root, &["steery", "driven", "conv-1"]).unwrap();
        assert!(open_regular_ro(&driven_file).is_ok());

        // Trusted top-level brain directory and regular file overlay succeed and return canonical
        // non-symlink paths so O_NOFOLLOW open_regular_ro works.
        let log = confined_existing_file(&overlay_root, &["brain", "conv-1", "log.jsonl"]).unwrap();
        assert_eq!(
            log,
            state_brain
                .join("conv-1")
                .join("log.jsonl")
                .canonicalize()
                .unwrap()
        );
        assert!(open_regular_ro(&log).is_ok());
        let hist = confined_existing_file(&overlay_root, &["history.jsonl"]).unwrap();
        assert_eq!(hist, state_history.canonicalize().unwrap());
        assert!(open_regular_ro(&hist).is_ok());

        // Untrusted top-level symlinks, `..` traversal, and nested symlinks inside session-state
        // are all still strictly rejected.
        assert!(ensure_confined_dir(&overlay_root, &["escape-outside", "child"]).is_err());
        assert!(ensure_confined_dir(&overlay_root, &["escape-dotdot", "child"]).is_err());
        assert!(ensure_confined_dir(&overlay_root, &["steery", "nested-escape", "child"]).is_err());
        assert!(
            confined_existing_file(&overlay_root, &["escape-outside", "secret.txt"]).is_none()
        );
        assert!(
            confined_existing_file(&overlay_root, &["escape-dotdot", "secret.txt"]).is_none()
        );
        assert!(
            confined_existing_file(&overlay_root, &["steery", "nested-escape", "secret.txt"])
                .is_none()
        );

        // X_STEERY_RUNTIME_DIR fallback works when STEERY_CONFIG_DIR is stripped.
        unsafe {
            std::env::remove_var("STEERY_CONFIG_DIR");
            std::env::set_var("X_STEERY_RUNTIME_DIR", &config_dir);
        }
        assert!(ensure_confined_dir(&overlay_root, &["steery", "running"]).is_ok());

        // Without either env var, overlay symlinks are refused fail-closed.
        unsafe {
            std::env::remove_var("X_STEERY_RUNTIME_DIR");
        }
        assert!(ensure_confined_dir(&overlay_root, &["steery", "driven"]).is_err());
        assert!(confined_existing_file(&overlay_root, &["history.jsonl"]).is_none());

        // Restore env.
        unsafe {
            match prev_cfg {
                Some(v) => std::env::set_var("STEERY_CONFIG_DIR", v),
                None => std::env::remove_var("STEERY_CONFIG_DIR"),
            }
            match prev_rt {
                Some(v) => std::env::set_var("X_STEERY_RUNTIME_DIR", v),
                None => std::env::remove_var("X_STEERY_RUNTIME_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
