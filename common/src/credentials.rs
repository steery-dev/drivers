//! When a harness last wrote its login's credentials here, in milliseconds since 1970: the
//! `signed_in_at` of `models` (protocol 18). A login writes them, and so does a token the
//! harness refreshed. Each driver names where its harness keeps them: a file, a macOS
//! keychain item, or both. A driver whose harness moves them into an item reads that item and
//! deletes it here ([`keychain_json`], [`keychain_forget`]).

use std::path::Path;

use serde_json::Value;

/// What `security` exits with where the keychain has no such item.
const NO_ITEM: i32 = 44;

/// When `file` last changed; none where it is not here.
pub fn file_written(file: &Path) -> Option<u64> {
    let at = std::fs::metadata(file)
        .and_then(|meta| meta.modified())
        .ok()?;
    let since = at.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

/// When the macOS keychain's generic password of `service`, and of `account` where named, was
/// last written: its `mdat`, as `security find-generic-password` prints the item's attributes,
/// without `-w` or `-g`, so never its secret: `"mdat"<timedate>=0x… "20260930092224Z\000"`.
/// None off macOS, and where it gave no such line.
pub async fn keychain_written(service: &str, account: Option<&str>) -> Option<u64> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut command = crate::program::helper(Path::new("/usr/bin/security"));
    command.args(["find-generic-password", "-s", service]);
    if let Some(account) = account {
        command.args(["-a", account]);
    }
    let answer = match crate::program::ask(command).await {
        Ok(answer) => answer,
        Err(why) => {
            eprintln!("security find-generic-password: {why}, so no sign-in time is read");
            return None;
        }
    };
    let printed = String::from_utf8_lossy(&answer.stdout);
    let stamp = printed
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("\"mdat\"<timedate>="))?
        .split('"')
        .nth(1)?;
    let digits = |at: std::ops::Range<usize>| stamp.get(at)?.parse::<u32>().ok();
    let at = chrono::NaiveDate::from_ymd_opt(
        i32::try_from(digits(0..4)?).ok()?,
        digits(4..6)?,
        digits(6..8)?,
    )?
    .and_hms_opt(digits(8..10)?, digits(10..12)?, digits(12..14)?)?;
    (stamp.get(14..15) == Some("Z"))
        .then(|| u64::try_from(at.and_utc().timestamp_millis()).ok())
        .flatten()
}

/// The JSON that the macOS keychain's generic password of `service` holds. None off macOS, and
/// where it has no such item. macOS asks its person nothing where `security` also made the
/// item, as it does for Claude Code.
pub async fn keychain_json(service: &str) -> Result<Option<Value>, String> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let mut command = crate::program::helper(Path::new("/usr/bin/security"));
    command.args(["find-generic-password", "-w", "-s", service]);
    let answer = crate::program::ask(command)
        .await
        .map_err(|why| format!("security find-generic-password: {why}"))?;
    match answer.code {
        Some(0) => {}
        Some(NO_ITEM) => return Ok(None),
        _ => return Err(format!("security find-generic-password: {}", answer.said)),
    }
    let printed = answer.stdout.trim_ascii();
    // `security` prints a password with a byte beyond ASCII in hexadecimal.
    let unhexed = || -> Option<Vec<u8>> {
        if !printed.len().is_multiple_of(2) {
            return None;
        }
        printed
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
            .collect()
    };
    serde_json::from_slice(printed)
        .ok()
        .or_else(|| serde_json::from_slice(&unhexed()?).ok())
        .map(Some)
        .ok_or_else(|| format!("the keychain item `{service}` holds no JSON"))
}

/// Delete the macOS keychain's generic password of `service`, where it has one.
pub async fn keychain_forget(service: &str) -> Result<(), String> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let mut command = crate::program::helper(Path::new("/usr/bin/security"));
    command.args(["delete-generic-password", "-s", service]);
    let answer = crate::program::ask(command)
        .await
        .map_err(|why| format!("security delete-generic-password: {why}"))?;
    match answer.code {
        Some(0 | NO_ITEM) => Ok(()),
        _ => Err(format!("security delete-generic-password: {}", answer.said)),
    }
}
