//! Shared millisecond timestamp conversions for transcripts, files, and kept doors.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Current wall-clock time in milliseconds since 1970-01-01T00:00:00Z.
pub fn now_ms() -> u64 {
    system_ms(SystemTime::now()).unwrap_or(0)
}

/// Milliseconds since 1970-01-01T00:00:00Z for `at`.
pub fn system_ms(at: SystemTime) -> Option<u64> {
    u64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

/// Milliseconds since 1970-01-01T00:00:00Z of an RFC 3339 timestamp string.
pub fn millis(at: &str) -> Option<u64> {
    let parsed = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    u64::try_from(parsed.timestamp_millis()).ok()
}

/// Milliseconds since 1970 of a path's last modification time (following symlinks).
pub fn modified_ms(path: &Path) -> Option<u64> {
    let at = std::fs::metadata(path).ok()?.modified().ok()?;
    system_ms(at)
}

/// Milliseconds since 1970 of a regular file's last modification time, refusing symlinks.
pub fn file_modified_ms(path: &Path) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    system_ms(meta.modified().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc3339_and_measures_now_ms() {
        assert_eq!(millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(millis("2026-10-01T13:19:26.216Z"), Some(1_790_860_766_216));
        assert_eq!(millis("not-a-timestamp"), None);
        assert!(now_ms() > 1_700_000_000_000);
        assert_eq!(system_ms(UNIX_EPOCH), Some(0));
    }
}
