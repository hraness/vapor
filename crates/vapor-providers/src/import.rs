//! Read-only discovery of legacy Claude / Codex / OH account profiles for `vapor pool import`.

use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use vapor_proto::{AccountId, AccountReadiness, AccountRecord, ProviderKind};

/// Scans legacy profile locations under `home_dir` without mutating any files:
///
/// 1. `<home_dir>/.local/state/diocles/claude-profiles/*/config`
/// 2. `<home_dir>/.config/oh/` (structured `accounts.json` / `config.json` and
///    `claude/*`, `codex/*`, `profiles/claude/*`, `profiles/codex/*` directories)
///
/// Returns deduplicated [`AccountRecord`] entries sorted deterministically by [`AccountId`].
pub fn discover_legacy_accounts(home_dir: &Path) -> Vec<AccountRecord> {
    let mut accounts = Vec::new();
    let mut seen_ids: BTreeSet<AccountId> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<(ProviderKind, PathBuf)> = BTreeSet::new();

    discover_diocles_claude_profiles(home_dir, &mut accounts, &mut seen_ids, &mut seen_dirs);
    discover_oh_config(home_dir, &mut accounts, &mut seen_ids, &mut seen_dirs);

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
        let key = (record.provider, PathBuf::from(dir));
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

fn discover_diocles_claude_profiles(
    home_dir: &Path,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let profiles_root = home_dir
        .join(".local")
        .join("state")
        .join("diocles")
        .join("claude-profiles");
    let Ok(entries) = fs::read_dir(&profiles_root) else {
        return;
    };

    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();

    for profile_dir in subdirs {
        let config_dir = profile_dir.join("config");
        if !config_dir.is_dir() {
            continue;
        }

        let dir_name = profile_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("profile");
        let short_name: String = dir_name.chars().take(12).collect();

        let label = extract_profile_label(&profile_dir, &config_dir)
            .unwrap_or_else(|| format!("claude-{short_name}"));
        let id_slug = sanitize_id_component(&label);

        push_unique(
            AccountRecord {
                id: AccountId(format!("claude:{id_slug}")),
                label,
                provider: ProviderKind::Claude,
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

fn extract_profile_label(profile_dir: &Path, config_dir: &Path) -> Option<String> {
    let candidates = [
        profile_dir.join("meta.json"),
        profile_dir.join("profile.json"),
        config_dir.join(".claude.json"),
    ];

    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };

        for key in ["label", "name", "email", "emailAddress"] {
            if let Some(s) = val.get(key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        if let Some(s) = val
            .get("oauthAccount")
            .and_then(|o| o.get("emailAddress"))
            .and_then(Value::as_str)
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    None
}

fn discover_oh_config(
    home_dir: &Path,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let oh_root = home_dir.join(".config").join("oh");
    if !oh_root.is_dir() {
        return;
    }

    // 1. Structured JSON manifests if present.
    for file_name in ["accounts.json", "config.json"] {
        let manifest = oh_root.join(file_name);
        if let Ok(raw) = fs::read_to_string(&manifest)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
        {
            parse_oh_manifest(&val, home_dir, accounts, seen_ids, seen_dirs);
        }
    }

    // 2. Conventional provider subdirectories under `~/.config/oh/`.
    let dir_layouts = [
        (oh_root.join("claude"), ProviderKind::Claude),
        (oh_root.join("codex"), ProviderKind::Codex),
        (
            oh_root.join("profiles").join("claude"),
            ProviderKind::Claude,
        ),
        (oh_root.join("profiles").join("codex"), ProviderKind::Codex),
    ];

    for (base, provider) in dir_layouts {
        let Ok(entries) = fs::read_dir(&base) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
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
                    id: AccountId(format!("{}:{slug}", provider.as_str())),
                    label: name.to_string(),
                    provider,
                    pinned_host: None,
                    config_dir: Some(subdir.to_string_lossy().into_owned()),
                    readiness: AccountReadiness::Ready,
                    usage: None,
                    active_sessions: 0,
                    active_frontier_sessions: 0,
                    supports_images: matches!(provider, ProviderKind::Claude | ProviderKind::Codex),
                },
                accounts,
                seen_ids,
                seen_dirs,
            );
        }
    }
}

fn parse_oh_manifest(
    val: &Value,
    home_dir: &Path,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let items: Vec<&Value> = if let Some(arr) = val.as_array() {
        arr.iter().collect()
    } else if let Some(arr) = val.get("accounts").and_then(Value::as_array) {
        arr.iter().collect()
    } else {
        Vec::new()
    };

    for item in items {
        let Some(provider_str) = item.get("provider").and_then(Value::as_str) else {
            continue;
        };
        let Some(provider) = parse_provider_kind(provider_str) else {
            continue;
        };

        let label = item
            .get("label")
            .or_else(|| item.get("name"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("imported")
            .to_string();

        let id_raw = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let id = match id_raw {
            Some(raw) if raw.contains(':') => AccountId(raw.to_string()),
            Some(raw) => AccountId(format!(
                "{}:{}",
                provider.as_str(),
                sanitize_id_component(raw)
            )),
            None => AccountId(format!(
                "{}:{}",
                provider.as_str(),
                sanitize_id_component(&label)
            )),
        };

        let config_dir = item
            .get("config_dir")
            .or_else(|| item.get("configDir"))
            .or_else(|| item.get("codex_home"))
            .or_else(|| item.get("claude_config_dir"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| expand_tilde(p, home_dir));

        push_unique(
            AccountRecord {
                id,
                label,
                provider,
                pinned_host: None,
                config_dir,
                readiness: AccountReadiness::Ready,
                usage: None,
                active_sessions: 0,
                active_frontier_sessions: 0,
                supports_images: matches!(provider, ProviderKind::Claude | ProviderKind::Codex),
            },
            accounts,
            seen_ids,
            seen_dirs,
        );
    }
}

fn parse_provider_kind(raw: &str) -> Option<ProviderKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude_code" | "claude-code" => Some(ProviderKind::Claude),
        "codex" | "openai-codex" => Some(ProviderKind::Codex),
        "antigravity" | "agy" => Some(ProviderKind::Antigravity),
        _ => None,
    }
}

fn expand_tilde(path: &str, home_dir: &Path) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        home_dir.join(rest).to_string_lossy().into_owned()
    } else if path == "~" {
        home_dir.to_string_lossy().into_owned()
    } else {
        path.to_string()
    }
}

fn sanitize_id_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "account".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-import-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn discovers_diocles_claude_profiles_and_oh_accounts_read_only() {
        let home = unique_temp_dir("discover");

        // 1. Diocles Claude profile with .claude.json email metadata.
        let p1_cfg = home.join(".local/state/diocles/claude-profiles/abcdef1234567890/config");
        fs::create_dir_all(&p1_cfg).unwrap();
        fs::write(
            p1_cfg.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"alice@example.com"}}"#,
        )
        .unwrap();

        // 2. Diocles Claude profile without metadata (falls back to directory prefix).
        let p2_cfg = home.join(".local/state/diocles/claude-profiles/9988776655443322/config");
        fs::create_dir_all(&p2_cfg).unwrap();

        // 3. OH config manifest + codex profile directory.
        let oh_dir = home.join(".config/oh");
        let oh_codex_dir = oh_dir.join("codex/work");
        fs::create_dir_all(&oh_codex_dir).unwrap();
        fs::write(
            oh_dir.join("accounts.json"),
            r#"{
                "accounts": [
                    {
                        "id": "codex:personal",
                        "label": "personal",
                        "provider": "codex",
                        "config_dir": "~/codex-personal"
                    }
                ]
            }"#,
        )
        .unwrap();

        let accounts = discover_legacy_accounts(&home);
        assert_eq!(accounts.len(), 4);

        let alice = accounts
            .iter()
            .find(|a| a.label == "alice@example.com")
            .expect("alice profile");
        assert_eq!(alice.provider, ProviderKind::Claude);
        assert_eq!(
            alice.config_dir.as_deref(),
            Some(p1_cfg.to_string_lossy().as_ref())
        );

        let fallback = accounts
            .iter()
            .find(|a| a.label == "claude-998877665544")
            .expect("fallback profile");
        assert_eq!(fallback.provider, ProviderKind::Claude);

        let codex_work = accounts
            .iter()
            .find(|a| a.id == AccountId("codex:work".to_string()))
            .expect("oh codex subdir");
        assert_eq!(codex_work.provider, ProviderKind::Codex);

        let codex_personal = accounts
            .iter()
            .find(|a| a.id == AccountId("codex:personal".to_string()))
            .expect("oh manifest account");
        assert_eq!(
            codex_personal.config_dir.as_deref(),
            Some(home.join("codex-personal").to_string_lossy().as_ref())
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn returns_empty_when_legacy_dirs_absent() {
        let home = unique_temp_dir("empty");
        let accounts = discover_legacy_accounts(&home);
        assert!(accounts.is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
