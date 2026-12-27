//! Persistent `0600` local door-token discovery and URL sanitization shared by every driver
//! that dials Steery's loopback WebSocket `/door`.
//!
//! Keeping the `/door` URL token-free on `--door` command-line `argv` prevents local users from
//! reading the door secret through `/bin/ps`; each turn process reads the `0600` `door-token`
//! file from Steery's config directory directly and sends it in the WebSocket `Authorization:
//! Bearer <token>` upgrade header.

use std::path::{Path, PathBuf};

/// File name of the persistent `0600` local door secret inside Steery's config directory.
pub const TOKEN_FILE: &str = "door-token";

/// Strip any `/t/<token>` path segment from a local door URL so command-line `argv` never
/// carries the door secret (even when an older staged `door` file or `STEERY_DOOR` value had it).
pub fn strip_url_token(url: &str) -> String {
    let Some(start) = url.find("/t/") else {
        return url.to_owned();
    };
    let after = &url[start + 3..];
    match after.find('/') {
        Some(slash) => format!("{}{}", &url[..start], &after[slash..]),
        None => url[..start].to_owned(),
    }
}

/// Path to `<steery_config>/door-token`, falling back to Steery's standard config directory
/// (`$STEERY_CONFIG_DIR`, `$XDG_CONFIG_HOME/steery`, or `$HOME/.config/steery`).
pub fn token_path(steery_config: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = steery_config {
        return Some(dir.join(TOKEN_FILE));
    }
    if let Some(dir) = std::env::var_os("STEERY_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join(TOKEN_FILE));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("steery").join(TOKEN_FILE));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".config/steery").join(TOKEN_FILE))
}

/// Read the trimmed persistent `0600` `door-token` secret, if present and non-empty.
pub fn read_token(steery_config: Option<&Path>) -> Option<String> {
    let path = token_path(steery_config)?;
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Format `Authorization: Bearer <token>` from the `0600` `door-token` file, if available.
pub fn bearer_header(steery_config: Option<&Path>) -> Option<String> {
    read_token(steery_config).map(|token| format!("Bearer {token}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_url_token_removes_token_segment() {
        assert_eq!(
            strip_url_token("ws://127.0.0.1:53127/t/secret123/door"),
            "ws://127.0.0.1:53127/door"
        );
        assert_eq!(
            strip_url_token("ws://127.0.0.1:53127/door"),
            "ws://127.0.0.1:53127/door"
        );
        assert_eq!(
            strip_url_token("http://127.0.0.1:53127/t/secret123"),
            "http://127.0.0.1:53127"
        );
    }

    #[test]
    fn read_token_loads_and_trims_config_dir_file() {
        let dir = std::env::temp_dir().join(format!("steery-door-token-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(read_token(Some(&dir)), None);
        std::fs::write(dir.join(TOKEN_FILE), "  abc123def  \n").unwrap();
        assert_eq!(read_token(Some(&dir)).as_deref(), Some("abc123def"));
        assert_eq!(
            bearer_header(Some(&dir)).as_deref(),
            Some("Bearer abc123def")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
