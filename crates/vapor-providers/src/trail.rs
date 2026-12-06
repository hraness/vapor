//! Shared contract with the versioned Vapor Trail companion in the release archive.
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
};
use vapor_proto::ProviderKind;

pub const ARCHIVE: &str = "vapor-trail-0.1.1.pyz";

pub fn archive_path() -> io::Result<PathBuf> {
    let path = std::env::current_exe()?.with_file_name(ARCHIVE);
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("missing {ARCHIVE} beside the executable; install the complete Vapor release"),
        ));
    }
    Ok(path)
}

pub fn provider(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Codex => "openai",
        ProviderKind::Claude => "anthropic",
        ProviderKind::Antigravity => "google",
    }
}

/// Compatible with Trail's Python account_key(provider, native_account_id).
pub fn account_key(kind: ProviderKind, subject: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(provider(kind));
    hash.update(b":");
    hash.update(subject);
    format!("{:x}", hash.finalize())
}

pub fn uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// Supply a native session identifier for a new interactive Claude child. Custom
/// argument modes may replace or resume the session; leave those invocations alone.
pub fn new_claude_id(args: &[String]) -> Option<String> {
    if !(args.is_empty() || (args.len() == 2 && args[0] == "--model")) {
        return None;
    }
    let value = (rand::random::<u128>() & !(0xf000_u128 << 64 | 0xc000_u128 << 48))
        | (0x4000_u128 << 64 | 0x8000_u128 << 48);
    let raw = format!("{value:032x}");
    Some(format!(
        "{}-{}-{}-{}-{}",
        &raw[..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..]
    ))
}

/// Bind to the directory originally opened by this child, including replacements at the same path.
#[cfg(unix)]
pub fn profile_key(path: &Path) -> Option<String> {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let path = path.canonicalize().ok()?;
    let metadata = path.metadata().ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(metadata.dev().to_le_bytes());
    hash.update(metadata.ino().to_le_bytes());
    hash.update(path.as_os_str().as_bytes());
    Some(format!("{:x}", hash.finalize()))
}

#[cfg(not(unix))]
pub fn profile_key(_: &Path) -> Option<String> {
    None
}

pub fn codex_subject(reading: &crate::codex_rpc::CodexRateLimitsReading) -> Option<String> {
    if !reading.verified_chatgpt {
        return None;
    }
    let id = reading.account_id.as_deref()?;
    match reading.plan.as_deref() {
        Some("plus" | "pro" | "prolite" | "promax" | "pro_lite" | "pro_plus" | "free" | "go") => {
            Some(id.to_owned())
        }
        _ => {
            let seat = reading.email.as_deref()?.trim().to_ascii_lowercase();
            if seat.is_empty() {
                return None;
            }
            serde_json::to_string(&(id, seat)).ok()
        }
    }
}

/// Returns the first-party organization/seat identity from the native CLI in this profile.
pub fn claude_subject(v: &Value, profile: &Path) -> Option<String> {
    if v.get("loggedIn")?.as_bool() != Some(true)
        || v.get("authMethod")?.as_str() != Some("claude.ai")
        || v.get("apiProvider")
            .and_then(Value::as_str)
            .is_some_and(|p| p != "firstParty")
    {
        return None;
    }
    if let Some(actual) = v.get("configDirectory").and_then(Value::as_str)
        && Path::new(actual).canonicalize().ok()? != profile.canonicalize().ok()?
    {
        return None;
    }
    let org = v.get("orgId")?.as_str()?.trim();
    let user = v
        .get("accountId")
        .and_then(Value::as_str)
        .or_else(|| v.get("email")?.as_str())?
        .trim();
    if user.is_empty() || org.is_empty() {
        return None;
    }
    serde_json::to_string(&(org, user.to_ascii_lowercase())).ok()
}

pub fn model_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 160
        && text.as_bytes()[0].is_ascii_alphanumeric()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._:-".contains(&b))
}
