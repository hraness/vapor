//! Read-only discovery of existing local Claude Code, Codex, and Antigravity
//! sign-ins for `vapor pool import`.
//!
//! Scans standard default CLI locations (never mutating credentials or reading tokens):
//! 1. **Claude Code:** `$CLAUDE_CONFIG_DIR` (if set) and `<home_dir>/.claude` (or `<home_dir>/.claude.json`).
//! 2. **Codex:** `$CODEX_HOME` (if set) and `<home_dir>/.codex`.
//! 3. **Antigravity (`agy`):** `<home_dir>/.gemini/antigravity-cli` (or `VAPOR_AGY_BIN` when set).
//! 4. **Vapor-managed profiles:** `<home_dir>/.config/vapor/profiles/<claude|codex>/*`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use vapor_proto::{AccountId, AccountReadiness, AccountRecord, HostId, ProviderKind};

/// Discovers existing local accounts under `home_dir` without mutating any files.
///
/// Returns deduplicated [`AccountRecord`] entries sorted deterministically by [`AccountId`].
pub fn discover_local_accounts(home_dir: &Path) -> Vec<AccountRecord> {
    if std::env::var_os("HOME").as_deref().map(Path::new) != Some(home_dir) {
        return discover_local_accounts_with_env(home_dir, None, None, false);
    }
    let claude_env = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let codex_env = std::env::var("CODEX_HOME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let agy_env_set = std::env::var("VAPOR_AGY_BIN")
        .ok()
        .is_some_and(|s| !s.trim().is_empty());

    discover_local_accounts_with_env(
        home_dir,
        claude_env.as_deref(),
        codex_env.as_deref(),
        agy_env_set,
    )
}

/// Deterministic variant of [`discover_local_accounts`] for unit testing with explicit env inputs.
pub fn discover_local_accounts_with_env(
    home_dir: &Path,
    claude_config_dir_env: Option<&Path>,
    codex_home_env: Option<&Path>,
    agy_env_set: bool,
) -> Vec<AccountRecord> {
    let mut accounts = Vec::new();
    let mut seen_ids: BTreeSet<AccountId> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<(ProviderKind, PathBuf)> = BTreeSet::new();

    discover_default_claude(
        home_dir,
        claude_config_dir_env,
        &mut accounts,
        &mut seen_ids,
        &mut seen_dirs,
    );
    discover_default_codex(
        home_dir,
        codex_home_env,
        &mut accounts,
        &mut seen_ids,
        &mut seen_dirs,
    );
    discover_local_antigravity(
        home_dir,
        agy_env_set,
        &mut accounts,
        &mut seen_ids,
        &mut seen_dirs,
    );
    discover_vapor_profiles(home_dir, &mut accounts, &mut seen_ids, &mut seen_dirs);

    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    accounts
}

fn push_unique(
    record: AccountRecord,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    if let Some(dir) = &record.config_dir {
        let path = PathBuf::from(dir);
        let key = (record.provider, path.canonicalize().unwrap_or(path));
        if seen_dirs.contains(&key) {
            return;
        }
        seen_dirs.insert(key);
    }

    let mut candidate = record;
    if seen_ids.contains(&candidate.id) {
        let base = candidate.id.0.clone();
        let mut idx = 2usize;
        while seen_ids.contains(&AccountId(format!("{base}-{idx}"))) {
            idx += 1;
        }
        candidate.id = AccountId(format!("{base}-{idx}"));
    }
    seen_ids.insert(candidate.id.clone());
    accounts.push(candidate);
}

fn discover_default_claude(
    home_dir: &Path,
    claude_config_dir_env: Option<&Path>,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(env_dir) = claude_config_dir_env
        && env_dir.is_dir()
    {
        candidates.push((env_dir.to_path_buf(), true));
    }

    let default_dir = home_dir.join(".claude");
    let default_json = home_dir.join(".claude.json");
    if default_dir.is_dir() || default_json.is_file() {
        candidates.push((default_dir, false));
    }

    for (config_dir, from_env) in candidates {
        let label = extract_claude_label(&config_dir, home_dir).unwrap_or_else(|| {
            if from_env {
                "Claude (env)".to_string()
            } else {
                "Claude (default)".to_string()
            }
        });
        let slug = sanitize_id_component(&label);
        let id = if slug == "claude-default" {
            AccountId("claude:default".to_string())
        } else {
            AccountId(format!("claude:{slug}"))
        };

        push_unique(
            AccountRecord {
                facets: Default::default(),
                id,
                label,
                provider: ProviderKind::Claude,
                host_id: None,
                pinned_host: None,
                config_dir: Some(config_dir.to_string_lossy().into_owned()),
                readiness: AccountReadiness::Ready,
                usage: None,
                active_sessions: 0,
                active_frontier_sessions: 0,
                supports_images: true,
            },
            accounts,
            seen_ids,
            seen_dirs,
        );
    }
}

fn discover_default_codex(
    home_dir: &Path,
    codex_home_env: Option<&Path>,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
    if let Some(env_dir) = codex_home_env
        && env_dir.is_dir()
    {
        candidates.push((env_dir.to_path_buf(), true));
    }

    let default_dir = home_dir.join(".codex");
    if default_dir.is_dir()
        && (default_dir.join("auth.json").is_file()
            || default_dir.join("config.toml").is_file()
            || default_dir.join("sessions").is_dir())
    {
        candidates.push((default_dir, false));
    }

    for (config_dir, from_env) in candidates {
        let label = if from_env {
            "Codex (env)"
        } else {
            "Codex (default)"
        }
        .to_string();
        let slug = sanitize_id_component(&label);
        let id = if slug == "codex-default" {
            AccountId("codex:default".to_string())
        } else {
            AccountId(format!("codex:{slug}"))
        };

        push_unique(
            AccountRecord {
                facets: Default::default(),
                id,
                label,
                provider: ProviderKind::Codex,
                host_id: None,
                pinned_host: None,
                config_dir: Some(config_dir.to_string_lossy().into_owned()),
                readiness: AccountReadiness::Ready,
                usage: None,
                active_sessions: 0,
                active_frontier_sessions: 0,
                supports_images: true,
            },
            accounts,
            seen_ids,
            seen_dirs,
        );
    }
}

fn discover_local_antigravity(
    home_dir: &Path,
    agy_env_set: bool,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let agy_dir = home_dir.join(".gemini").join("antigravity-cli");
    if !agy_dir.is_dir() && !agy_env_set {
        return;
    }

    let host = local_hostname();
    let config_dir = agy_dir
        .is_dir()
        .then(|| agy_dir.to_string_lossy().into_owned());

    push_unique(
        AccountRecord {
            facets: Default::default(),
            id: AccountId("antigravity:local".to_string()),
            label: "Antigravity (local)".to_string(),
            provider: ProviderKind::Antigravity,
            host_id: None,
            pinned_host: Some(HostId(host)),
            config_dir,
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: false,
        },
        accounts,
        seen_ids,
        seen_dirs,
    );
}

fn discover_vapor_profiles(
    home_dir: &Path,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let profiles_root = home_dir.join(".config").join("vapor").join("profiles");
    let layouts = [
        (profiles_root.join("claude"), ProviderKind::Claude),
        (profiles_root.join("codex"), ProviderKind::Codex),
    ];

    let Ok(physical_home) = home_dir.canonicalize() else {
        return;
    };
    for (base, provider) in layouts {
        // Generated profiles must reside under the physical owner home. A symlink is
        // not a declaration that Vapor may operate another application's directory.
        let Ok(relative) = base.strip_prefix(home_dir) else {
            continue;
        };
        if base.canonicalize().ok().as_ref() != Some(&physical_home.join(relative)) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|ty| ty.is_dir()))
            .map(|e| e.path())
            .collect();
        subdirs.sort();

        for subdir in subdirs {
            let Some(name) = subdir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            let slug = sanitize_id_component(name);
            push_unique(
                AccountRecord {
                    facets: Default::default(),
                    id: AccountId(format!("{}:{slug}", provider.as_str())),
                    label: name.to_string(),
                    provider,
                    host_id: None,
                    pinned_host: None,
                    config_dir: Some(subdir.to_string_lossy().into_owned()),
                    readiness: AccountReadiness::Ready,
                    usage: None,
                    active_sessions: 0,
                    active_frontier_sessions: 0,
                    supports_images: true,
                },
                accounts,
                seen_ids,
                seen_dirs,
            );
        }
    }
}

fn extract_claude_label(config_dir: &Path, home_dir: &Path) -> Option<String> {
    let candidates = [
        config_dir.join(".claude.json"),
        home_dir.join(".claude.json"),
    ];
    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(email) = val
            .get("oauthAccount")
            .and_then(|o| o.get("emailAddress"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(email.to_string());
        }
        for key in ["email", "emailAddress"] {
            if let Some(s) = val
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn local_hostname() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(raw) = fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "local".to_string()
}

pub fn sanitize_id_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "account".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(name: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-import-test-{name}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discovers_standard_claude_codex_and_antigravity_sign_ins() {
        let home = unique_temp_dir("standard");

        let claude_dir = home.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"dev@example.com"}}"#,
        )
        .unwrap();

        let codex_dir = home.join(".codex");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::write(
            codex_dir.join("auth.json"),
            r#"{"email":"codex@example.com"}"#,
        )
        .unwrap();

        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&agy_dir).unwrap();

        let accounts = discover_local_accounts_with_env(&home, None, None, false);
        assert_eq!(accounts.len(), 3);

        let claude = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Claude)
            .unwrap();
        assert_eq!(claude.label, "dev@example.com");
        assert_eq!(
            claude.config_dir.as_deref(),
            Some(claude_dir.to_string_lossy().as_ref())
        );

        let codex = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Codex)
            .unwrap();
        assert_eq!(codex.label, "Codex (default)");
        assert_eq!(
            codex.config_dir.as_deref(),
            Some(codex_dir.to_string_lossy().as_ref())
        );

        let agy = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Antigravity)
            .unwrap();
        assert_eq!(agy.id, AccountId("antigravity:local".to_string()));
        assert!(!agy.supports_images);
        assert!(agy.pinned_host.is_some());

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn discovers_env_override_dirs_and_vapor_managed_profiles() {
        let home = unique_temp_dir("env-and-profiles");
        let custom_claude = home.join("custom-claude");
        let custom_codex = home.join("custom-codex");
        fs::create_dir_all(&custom_claude).unwrap();
        fs::create_dir_all(&custom_codex).unwrap();

        let vapor_work = home.join(".config/vapor/profiles/claude/work");
        fs::create_dir_all(&vapor_work).unwrap();

        let accounts = discover_local_accounts_with_env(
            &home,
            Some(&custom_claude),
            Some(&custom_codex),
            true,
        );
        assert_eq!(accounts.len(), 4);
        assert!(
            accounts
                .iter()
                .any(|a| a.id == AccountId("claude:work".to_string()))
        );
        assert!(
            accounts
                .iter()
                .any(|a| a.id == AccountId("antigravity:local".to_string()))
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn returns_empty_when_nothing_is_signed_in() {
        let home = unique_temp_dir("empty");
        let accounts = discover_local_accounts_with_env(&home, None, None, false);
        assert!(accounts.is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
