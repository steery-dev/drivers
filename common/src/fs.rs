//! Shared owner-only filesystem helpers across Steery harness drivers:
//! - [`create_dir_0700`] creates private directories with `0700` mode at creation time on Unix
//!   (no `create_dir_all` + `set_permissions` TOCTOU window) and tightens existing directories.
//! - [`write_json_0600`] atomically writes pretty-printed JSON with `0600` permissions via a
//!   same-directory temp file, `sync_all`, and `rename`.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

/// Create `path` (and any missing parent directories) with owner-only `0700` permissions on Unix,
/// and tighten `path` itself to `0700` when it already exists.
pub fn create_dir_0700(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(path)?;
    Ok(())
}

/// Atomically write raw `bytes` to `path` with owner-only `0600` permissions on Unix.
///
/// Missing parent directories are created with `0700` mode without altering permissions on any
/// already-existing parent directory (such as `/tmp` or `$HOME`).
pub fn write_bytes_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        #[cfg(unix)]
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        #[cfg(not(unix))]
        std::fs::create_dir_all(parent)?;
    }

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("file");
    let tmp_name = format!(".{file_name}.tmp-{}-{seq}", std::process::id());
    let tmp = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    };

    let write_res: std::io::Result<()> = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

/// Atomically write pretty-printed JSON to `path` with owner-only `0600` permissions on Unix.
pub fn write_json_0600(path: &Path, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    write_bytes_0600(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_root(tag: &str) -> PathBuf {
        static TEST_SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "steery-common-fs-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn create_dir_0700_creates_and_tightens_permissions() {
        let root = temp_root("dir");
        let nested = root.join("nested").join("iso");
        create_dir_0700(&nested).unwrap();
        assert!(nested.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);

            // Re-running tightens an existing directory with looser permissions.
            std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755)).unwrap();
            create_dir_0700(&nested).unwrap();
            let tightened = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(tightened, 0o700);
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_json_0600_is_atomic_and_owner_only() {
        let root = temp_root("json");
        let path = root.join("sub").join(".credentials.json");
        write_json_0600(&path, &json!({ "token": "first" })).unwrap();
        write_json_0600(&path, &json!({ "token": "second" })).unwrap();

        let parsed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(parsed, json!({ "token": "second" }));

        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![".credentials.json".to_owned()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            let dir_mode = std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
