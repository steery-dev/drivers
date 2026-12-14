use std::path::Path;
use std::process::Command;

/// Runs the TypeScript plugin regression suite (`plugin/extension.test.ts`) when a Node.js
/// runtime with built-in TypeScript stripping (v22.18+) is available on `PATH`.
#[test]
fn plugin_stale_ctx_timers_regression() {
    let Ok(out) = Command::new("node").arg("--version").output() else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let version = String::from_utf8_lossy(&out.stdout);
    let trimmed = version.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if major < 22 || (major == 22 && minor < 18) {
        return;
    }

    let test_file = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin/extension.test.ts");
    let status = Command::new("node")
        .arg("--test")
        .arg(&test_file)
        .status()
        .expect("spawn node --test");
    assert!(
        status.success(),
        "node --test {} failed with {status}",
        test_file.display()
    );
}
