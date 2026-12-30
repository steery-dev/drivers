//! `bundle-gather` brings the sign-in Claude Code moved into the macOS Keychain back into the
//! bundle's `.credentials.json` and deletes the Keychain item, using an isolated temporary
//! Keychain under a temporary `HOME` so the host user's Keychain is never touched.

#![cfg(target_os = "macos")]

use std::fmt::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

const DRIVER: &str = env!("CARGO_BIN_EXE_steery-driver-claude-code");

struct TempKeychain {
    home: PathBuf,
    keychain: PathBuf,
}

impl TempKeychain {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!(
            "steery-claude-gather-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(base.join("Library/Keychains")).unwrap();
        std::fs::create_dir_all(base.join("Library/Preferences")).unwrap();
        let home = std::fs::canonicalize(&base).unwrap();
        let keychain = home.join("Library/Keychains/login.keychain-db");

        let created = Self::run_security(
            &home,
            &[
                "create-keychain",
                "-p",
                "testpw",
                keychain.to_str().unwrap(),
            ],
        );
        assert!(
            created.status.success(),
            "create-keychain failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let default = Self::run_security(
            &home,
            &[
                "default-keychain",
                "-d",
                "user",
                "-s",
                keychain.to_str().unwrap(),
            ],
        );
        assert!(
            default.status.success(),
            "default-keychain failed: {}",
            String::from_utf8_lossy(&default.stderr)
        );
        let listed = Self::run_security(
            &home,
            &[
                "list-keychains",
                "-d",
                "user",
                "-s",
                keychain.to_str().unwrap(),
            ],
        );
        assert!(
            listed.status.success(),
            "list-keychains failed: {}",
            String::from_utf8_lossy(&listed.stderr)
        );
        Self { home, keychain }
    }

    fn run_security(home: &Path, args: &[&str]) -> Output {
        Command::new("/usr/bin/security")
            .env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .args(args)
            .output()
            .unwrap()
    }

    fn put(&self, service: &str, password: &str) {
        let out = Self::run_security(
            &self.home,
            &[
                "add-generic-password",
                "-U",
                "-s",
                service,
                "-a",
                "steery-test",
                "-w",
                password,
                self.keychain.to_str().unwrap(),
            ],
        );
        assert!(
            out.status.success(),
            "add-generic-password failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn has(&self, service: &str) -> bool {
        let out = Self::run_security(&self.home, &["find-generic-password", "-w", "-s", service]);
        match out.status.code() {
            Some(0) => true,
            Some(44) => false,
            other => panic!(
                "unexpected find-generic-password exit {other:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            ),
        }
    }

    fn gather(&self, config_dir: &Path, bundle_marker: bool) -> Output {
        let mut cmd = Command::new(DRIVER);
        cmd.env_clear()
            .env("HOME", &self.home)
            .env("PATH", "/usr/bin:/bin")
            .env("CLAUDE_CONFIG_DIR", config_dir)
            .arg("bundle-gather");
        if bundle_marker {
            cmd.env("STEERY_CLAUDE_BUNDLE", "1");
        }
        cmd.output().unwrap()
    }
}

impl Drop for TempKeychain {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn service_for(dir: &Path) -> String {
    let mut service = "Claude Code-credentials-".to_owned();
    for byte in &Sha256::digest(dir.as_os_str().as_encoded_bytes())[..4] {
        let _ = write!(service, "{byte:02x}");
    }
    service
}

fn credentials(access: &str, refresh: &str, expires_at: i64, note: &str) -> Value {
    json!({
        "claudeAiOauth": {
            "accessToken": access,
            "refreshToken": refresh,
            "expiresAt": expires_at,
            "note": note,
        }
    })
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[test]
fn bundle_gather_moves_keychain_sign_in_to_file_and_cleans_up() {
    let kc = TempKeychain::new();
    let overlay = kc.home.join("overlay/claude");
    std::fs::create_dir_all(&overlay).unwrap();
    let cred_file = overlay.join(".credentials.json");
    let service = service_for(&overlay);

    // 1. Missing STEERY_CLAUDE_BUNDLE or relative CLAUDE_CONFIG_DIR refuses without touching Keychain.
    let initial = credentials("acc-1", "rt-1", 2_000, "caf\u{00e9}");
    kc.put(&service, &initial.to_string());
    assert!(!kc.gather(&overlay, false).status.success());
    assert!(kc.has(&service));
    assert!(!kc
        .gather(Path::new("relative/claude"), true)
        .status
        .success());
    assert!(kc.has(&service));

    // 2. File deleted by Claude Code, non-ASCII UTF-8 JSON stored in Keychain (security prints hex):
    //    bundle-gather writes 0600 .credentials.json and deletes the Keychain item.
    let out = kc.gather(&overlay, true);
    assert!(
        out.status.success(),
        "gather failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!kc.has(&service));
    assert_eq!(read_json(&cred_file), initial);
    assert_eq!(
        std::fs::metadata(&cred_file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 3. Keychain holds a newer sign-in than .credentials.json: replaces file and deletes item.
    let newer = credentials("acc-2", "rt-2", 3_000, "fresh");
    kc.put(&service, &newer.to_string());
    let out = kc.gather(&overlay, true);
    assert!(
        out.status.success(),
        "gather newer failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!kc.has(&service));
    assert_eq!(read_json(&cred_file), newer);

    // 4. Keychain holds an older sign-in than .credentials.json: keeps file and deletes stale item.
    let older = credentials("acc-old", "rt-old", 2_500, "stale");
    kc.put(&service, &older.to_string());
    let out = kc.gather(&overlay, true);
    assert!(
        out.status.success(),
        "gather older failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!kc.has(&service));
    assert_eq!(read_json(&cred_file), newer);

    // 5. No Keychain item: succeeds as a no-op and keeps the file intact.
    let out = kc.gather(&overlay, true);
    assert!(out.status.success());
    assert_eq!(read_json(&cred_file), newer);

    // 6. Wiped overlay folder: deletes leftover Keychain item (even non-JSON) without recreating dir.
    std::fs::remove_dir_all(&overlay).unwrap();
    kc.put(&service, "not-json-leftover");
    let out = kc.gather(&overlay, true);
    assert!(
        out.status.success(),
        "gather wiped failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!kc.has(&service));
    assert!(!overlay.exists());
}
