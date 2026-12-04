//! Read-only discovery of legacy Claude / Codex / OH / Antigravity account profiles for `vapor pool import`.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use vapor_proto::{AccountId, AccountReadiness, AccountRecord, HostId, ProviderKind};

/// Scans legacy profile locations under `home_dir` without mutating any files:
///
/// 1. `<home_dir>/.config/diocles/config.json` (human-readable label map only; no secrets)
/// 2. `<home_dir>/.local/state/diocles/claude-profiles/*/config`
/// 3. `<home_dir>/.local/state/diocles/codex-profiles/*`
/// 4. `<home_dir>/.config/oh/` (structured `accounts.json` / `config.json` and
///    `claude/*`, `codex/*`, `profiles/claude/*`, `profiles/codex/*` directories)
/// 5. Local Antigravity CLI (`<home_dir>/.gemini/antigravity-cli` or `VAPOR_AGY_BIN`/`OH_AGY_BIN`)
///
/// Returns deduplicated [`AccountRecord`] entries sorted deterministically by [`AccountId`].
pub fn discover_legacy_accounts(home_dir: &Path) -> Vec<AccountRecord> {
    let mut accounts = Vec::new();
    let mut seen_ids: BTreeSet<AccountId> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<(ProviderKind, PathBuf)> = BTreeSet::new();
    let labels = load_diocles_profile_labels(home_dir);

    discover_diocles_claude_profiles(
        home_dir,
        &labels,
        &mut accounts,
        &mut seen_ids,
        &mut seen_dirs,
    );
    discover_diocles_codex_profiles(
        home_dir,
        &labels,
        &mut accounts,
        &mut seen_ids,
        &mut seen_dirs,
    );
    discover_oh_config(home_dir, &mut accounts, &mut seen_ids, &mut seen_dirs);
    discover_local_antigravity(home_dir, &mut accounts, &mut seen_ids, &mut seen_dirs);

    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    accounts
}

#[derive(Debug, Default)]
struct DioclesLabelMap {
    claude: BTreeMap<String, String>,
    codex: BTreeMap<String, String>,
    shared: BTreeMap<String, String>,
}

impl DioclesLabelMap {
    fn resolve(&self, provider: ProviderKind, dir_name: &str, config_dir: &Path) -> Option<String> {
        let primary = match provider {
            ProviderKind::Claude => &self.claude,
            ProviderKind::Codex => &self.codex,
            ProviderKind::Antigravity => &self.shared,
        };
        let config_str = config_dir.to_string_lossy();
        let candidates = [dir_name, config_str.as_ref()];
        for map in [primary, &self.shared] {
            for key in candidates {
                if let Some(label) = map.get(key).or_else(|| map.get(&key.to_ascii_lowercase())) {
                    return Some(label.clone());
                }
            }
        }
        None
    }
}

/// Reads human-readable profile labels from `<home_dir>/.config/diocles/config.json`.
///
/// Only inspects non-secret identity/label fields (`label`, `name`, `id`, `email`,
/// `emailAddress`, `profileKey`, `hash`, `dir`, `configDir`, `home`). Never reads
/// or exposes tokens, API keys, cookies, or credentials.
fn load_diocles_profile_labels(home_dir: &Path) -> DioclesLabelMap {
    let mut out = DioclesLabelMap::default();
    let path = home_dir.join(".config").join("diocles").join("config.json");
    let Ok(raw) = fs::read_to_string(&path) else {
        return out;
    };
    let Ok(root) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };

    for key in ["localClaude", "local_claude", "claude"] {
        if let Some(section) = root.get(key) {
            if let Some(profiles) = section.get("profiles") {
                ingest_diocles_profiles(profiles, &mut out.claude);
            } else {
                ingest_diocles_profiles(section, &mut out.claude);
            }
        }
    }
    if let Some(profiles) = root
        .get("claudeProfiles")
        .or_else(|| root.get("claude_profiles"))
    {
        ingest_diocles_profiles(profiles, &mut out.claude);
    }

    for key in ["localCodex", "local_codex", "codex"] {
        if let Some(section) = root.get(key) {
            if let Some(profiles) = section.get("profiles") {
                ingest_diocles_profiles(profiles, &mut out.codex);
            } else {
                ingest_diocles_profiles(section, &mut out.codex);
            }
        }
    }
    if let Some(profiles) = root
        .get("codexProfiles")
        .or_else(|| root.get("codex_profiles"))
    {
        ingest_diocles_profiles(profiles, &mut out.codex);
    }

    if let Some(profiles) = root.get("profiles") {
        ingest_diocles_profiles(profiles, &mut out.shared);
    }

    out
}

fn ingest_diocles_profiles(val: &Value, target: &mut BTreeMap<String, String>) {
    match val {
        Value::Object(map) => {
            for (entry_key, entry_val) in map {
                match entry_val {
                    Value::String(s) => {
                        let trimmed = s.trim();
                        if !trimmed.is_empty() {
                            insert_label_key(target, entry_key, trimmed);
                        }
                    }
                    Value::Object(_) => {
                        ingest_diocles_profile_object(Some(entry_key), entry_val, target);
                    }
                    _ => {}
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                if item.is_object() {
                    ingest_diocles_profile_object(None, item, target);
                }
            }
        }
        _ => {}
    }
}

fn ingest_diocles_profile_object(
    map_key: Option<&str>,
    entry: &Value,
    target: &mut BTreeMap<String, String>,
) {
    let Some(obj) = entry.as_object() else {
        return;
    };

    let explicit_label = ["label", "name", "displayName", "display_name"]
        .into_iter()
        .find_map(|k| non_empty_str(obj.get(k)));
    let id_str = non_empty_str(obj.get("id"));
    let email_str =
        non_empty_str(obj.get("email")).or_else(|| non_empty_str(obj.get("emailAddress")));

    let label = explicit_label
        .or_else(|| id_str.filter(|s| !looks_like_hex_hash(s)))
        .or_else(|| {
            map_key
                .map(str::trim)
                .filter(|s| !s.is_empty() && !looks_like_hex_hash(s))
        })
        .or(email_str)
        .or(id_str);

    let Some(label) = label else {
        return;
    };

    if let Some(k) = map_key {
        insert_label_key(target, k, label);
    }
    for key_field in [
        "id",
        "hash",
        "profileKey",
        "profile_key",
        "dir",
        "dirName",
        "dir_name",
        "configDir",
        "config_dir",
        "home",
    ] {
        if let Some(val) = non_empty_str(obj.get(key_field)) {
            insert_label_key(target, val, label);
        }
    }

    if let Some(email) = email_str {
        insert_label_key(target, email, label);
        // Diocles profile directories are commonly named sha256(JSON.stringify(email)).
        if let Ok(quoted) = serde_json::to_string(email) {
            insert_label_key(target, &sha256_hex(&quoted), label);
        }
        let lower_email = email.to_ascii_lowercase();
        if let Ok(quoted_lower) = serde_json::to_string(&lower_email) {
            insert_label_key(target, &sha256_hex(&quoted_lower), label);
        }
        insert_label_key(target, &sha256_hex(email), label);
        insert_label_key(target, &sha256_hex(&lower_email), label);
    }
}

fn insert_label_key(target: &mut BTreeMap<String, String>, key: &str, label: &str) {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return;
    }
    target
        .entry(trimmed.to_string())
        .or_insert_with(|| label.to_string());
    target
        .entry(trimmed.to_ascii_lowercase())
        .or_insert_with(|| label.to_string());
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn looks_like_hex_hash(s: &str) -> bool {
    s.len() >= 32 && s.chars().all(|c| c.is_ascii_hexdigit())
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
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
    labels: &DioclesLabelMap,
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
        let Some(dir_name) = profile_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if dir_name.starts_with('.') {
            continue;
        }

        let config_dir = profile_dir.join("config");
        if !config_dir.is_dir() {
            continue;
        }

        let short_name: String = dir_name.chars().take(12).collect();

        let label = labels
            .resolve(ProviderKind::Claude, dir_name, &config_dir)
            .or_else(|| extract_profile_label(&profile_dir, &config_dir))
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

fn discover_diocles_codex_profiles(
    home_dir: &Path,
    labels: &DioclesLabelMap,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    let profiles_root = home_dir
        .join(".local")
        .join("state")
        .join("diocles")
        .join("codex-profiles");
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
        let Some(dir_name) = profile_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if dir_name.starts_with('.') {
            continue;
        }

        let config_sub = profile_dir.join("config");
        let home_sub = profile_dir.join("home");
        let codex_home = if config_sub.is_dir() {
            config_sub
        } else if home_sub.is_dir() {
            home_sub
        } else {
            profile_dir.clone()
        };

        let short_name: String = dir_name.chars().take(12).collect();

        let label = labels
            .resolve(ProviderKind::Codex, dir_name, &codex_home)
            .or_else(|| extract_codex_profile_label(&profile_dir, &codex_home))
            .unwrap_or_else(|| format!("codex-{short_name}"));
        let id_slug = sanitize_id_component(&label);

        push_unique(
            AccountRecord {
                id: AccountId(format!("codex:{id_slug}")),
                label,
                provider: ProviderKind::Codex,
                pinned_host: None,
                config_dir: Some(codex_home.to_string_lossy().into_owned()),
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
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) {
    discover_local_antigravity_with_env(
        home_dir,
        |key| std::env::var(key).ok(),
        local_hostname,
        accounts,
        seen_ids,
        seen_dirs,
    );
}

fn discover_local_antigravity_with_env<F, H>(
    home_dir: &Path,
    lookup_env: F,
    hostname_fn: H,
    accounts: &mut Vec<AccountRecord>,
    seen_ids: &mut BTreeSet<AccountId>,
    seen_dirs: &mut BTreeSet<(ProviderKind, PathBuf)>,
) where
    F: Fn(&str) -> Option<String>,
    H: FnOnce() -> String,
{
    let agy_dir = home_dir.join(".gemini").join("antigravity-cli");
    let has_env_bin = ["VAPOR_AGY_BIN", "OH_AGY_BIN"].into_iter().any(|key| {
        lookup_env(key)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    });

    if !agy_dir.exists() && !has_env_bin {
        return;
    }

    let config_dir = agy_dir
        .exists()
        .then(|| agy_dir.to_string_lossy().into_owned());

    push_unique(
        AccountRecord {
            id: AccountId("antigravity:local".to_string()),
            label: "Antigravity (local)".to_string(),
            provider: ProviderKind::Antigravity,
            pinned_host: Some(HostId(hostname_fn())),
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

fn local_hostname() -> String {
    for key in ["VAPOR_HOST_ID", "HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(output) = std::process::Command::new("hostname").output()
        && output.status.success()
    {
        let raw = String::from_utf8_lossy(&output.stdout);
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "localhost".to_string()
}

fn extract_profile_label(profile_dir: &Path, config_dir: &Path) -> Option<String> {
    let candidates = [
        profile_dir.join("meta.json"),
        profile_dir.join("profile.json"),
        profile_dir.join("binding.json"),
        config_dir.join(".claude.json"),
    ];

    for path in candidates {
        if let Some(label) = extract_label_from_json_file(&path) {
            return Some(label);
        }
    }

    None
}

fn extract_codex_profile_label(profile_dir: &Path, codex_home: &Path) -> Option<String> {
    let candidates = [
        profile_dir.join("meta.json"),
        profile_dir.join("profile.json"),
        profile_dir.join("binding.json"),
        codex_home.join("meta.json"),
        codex_home.join("auth.json"),
        profile_dir.join("auth.json"),
    ];

    for path in candidates {
        if let Some(label) = extract_label_from_json_file(&path) {
            return Some(label);
        }
    }

    None
}

/// Extracts only non-secret identity labels from a profile metadata JSON file.
fn extract_label_from_json_file(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let val = serde_json::from_str::<Value>(&raw).ok()?;

    for key in ["label", "name", "email", "emailAddress"] {
        if let Some(s) = non_empty_str(val.get(key)) {
            return Some(s.to_string());
        }
    }
    if let Some(s) = non_empty_str(val.get("id")).filter(|s| !looks_like_hex_hash(s)) {
        return Some(s.to_string());
    }
    for container in ["oauthAccount", "account", "user"] {
        if let Some(obj) = val.get(container) {
            for key in ["label", "name", "email", "emailAddress"] {
                if let Some(s) = non_empty_str(obj.get(key)) {
                    return Some(s.to_string());
                }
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

    #[test]
    fn discovers_diocles_codex_profiles_and_skips_hidden_and_files() {
        let home = unique_temp_dir("codex");
        let codex_root = home.join(".local/state/diocles/codex-profiles");
        fs::create_dir_all(&codex_root).unwrap();

        // File that must be skipped (e.g., authority.json).
        fs::write(codex_root.join("authority.json"), r#"{"host":"mac"}"#).unwrap();

        // Hidden directory that must be skipped.
        let hidden = codex_root.join(".isolation-control/config");
        fs::create_dir_all(&hidden).unwrap();

        // Profile 1: uses `<dir>/config` as CODEX_HOME, label from meta.json.
        let p1 = codex_root.join("1111222233334444");
        let p1_cfg = p1.join("config");
        fs::create_dir_all(&p1_cfg).unwrap();
        fs::write(p1.join("meta.json"), r#"{"label":"codex-work"}"#).unwrap();

        // Profile 2: no `<dir>/config` or `<dir>/home`, uses `<dir>` itself as CODEX_HOME, label from auth.json.
        let p2 = codex_root.join("5555666677778888");
        fs::create_dir_all(&p2).unwrap();
        fs::write(
            p2.join("auth.json"),
            r#"{"email":"bob@example.com","tokens":{"access_token":"secret-do-not-expose"}}"#,
        )
        .unwrap();

        // Profile 3: fallback label when no metadata exists.
        let p3 = codex_root.join("aaaa1111bbbb2222");
        fs::create_dir_all(&p3).unwrap();

        let accounts = discover_legacy_accounts(&home);
        assert_eq!(accounts.len(), 3);

        let work = accounts
            .iter()
            .find(|a| a.label == "codex-work")
            .expect("codex-work profile");
        assert_eq!(work.provider, ProviderKind::Codex);
        assert_eq!(work.id, AccountId("codex:codex-work".to_string()));
        assert_eq!(
            work.config_dir.as_deref(),
            Some(p1_cfg.to_string_lossy().as_ref())
        );
        assert!(work.supports_images);

        let bob = accounts
            .iter()
            .find(|a| a.label == "bob@example.com")
            .expect("bob profile");
        assert_eq!(bob.provider, ProviderKind::Codex);
        assert_eq!(
            bob.config_dir.as_deref(),
            Some(p2.to_string_lossy().as_ref())
        );

        let fallback = accounts
            .iter()
            .find(|a| a.label == "codex-aaaa1111bbbb")
            .expect("fallback codex profile");
        assert_eq!(fallback.provider, ProviderKind::Codex);

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn maps_human_readable_labels_from_diocles_config_json() {
        let home = unique_temp_dir("diocles-config");

        let claude_email = "hraness@example.com";
        let claude_hash = sha256_hex(&serde_json::to_string(claude_email).unwrap());
        let claude_cfg = home
            .join(".local/state/diocles/claude-profiles")
            .join(&claude_hash)
            .join("config");
        fs::create_dir_all(&claude_cfg).unwrap();

        let codex_hash = "deadbeefcafebabe0011223344556677";
        let codex_dir = home
            .join(".local/state/diocles/codex-profiles")
            .join(codex_hash);
        fs::create_dir_all(&codex_dir).unwrap();

        let diocles_cfg_dir = home.join(".config/diocles");
        fs::create_dir_all(&diocles_cfg_dir).unwrap();
        fs::write(
            diocles_cfg_dir.join("config.json"),
            format!(
                r#"{{
                    "localClaude": {{
                        "profiles": {{
                            "hraness": {{
                                "id": "hraness",
                                "email": "{claude_email}",
                                "token": "super-secret-token"
                            }}
                        }}
                    }},
                    "localCodex": {{
                        "profiles": [
                            {{
                                "hash": "{codex_hash}",
                                "label": "team-codex",
                                "apiKey": "sk-secret"
                            }}
                        ]
                    }}
                }}"#
            ),
        )
        .unwrap();

        let accounts = discover_legacy_accounts(&home);
        assert_eq!(accounts.len(), 2);

        let claude = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Claude)
            .expect("claude account");
        assert_eq!(claude.label, "hraness");
        assert_eq!(claude.id, AccountId("claude:hraness".to_string()));

        let codex = accounts
            .iter()
            .find(|a| a.provider == ProviderKind::Codex)
            .expect("codex account");
        assert_eq!(codex.label, "team-codex");
        assert_eq!(codex.id, AccountId("codex:team-codex".to_string()));

        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn discovers_local_antigravity_from_dir_or_env() {
        let home = unique_temp_dir("agy-dir");
        let agy_dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&agy_dir).unwrap();

        let accounts = discover_legacy_accounts(&home);
        assert_eq!(accounts.len(), 1);
        let agy = &accounts[0];
        assert_eq!(agy.id, AccountId("antigravity:local".to_string()));
        assert_eq!(agy.label, "Antigravity (local)");
        assert_eq!(agy.provider, ProviderKind::Antigravity);
        assert!(agy.pinned_host.is_some());
        assert!(!agy.supports_images);
        assert_eq!(
            agy.config_dir.as_deref(),
            Some(agy_dir.to_string_lossy().as_ref())
        );

        // Also test discovery via VAPOR_AGY_BIN when ~/.gemini/antigravity-cli is absent.
        let empty_home = unique_temp_dir("agy-env");
        let mut env_accounts = Vec::new();
        let mut seen_ids = BTreeSet::new();
        let mut seen_dirs = BTreeSet::new();
        discover_local_antigravity_with_env(
            &empty_home,
            |k| (k == "VAPOR_AGY_BIN").then(|| "/usr/local/bin/agy".to_string()),
            || "test-host".to_string(),
            &mut env_accounts,
            &mut seen_ids,
            &mut seen_dirs,
        );
        assert_eq!(env_accounts.len(), 1);
        assert_eq!(
            env_accounts[0].id,
            AccountId("antigravity:local".to_string())
        );
        assert_eq!(env_accounts[0].label, "Antigravity (local)");
        assert_eq!(
            env_accounts[0].pinned_host,
            Some(HostId("test-host".to_string()))
        );
        assert!(!env_accounts[0].supports_images);
        assert_eq!(env_accounts[0].config_dir, None);

        let _ = fs::remove_dir_all(&home);
        let _ = fs::remove_dir_all(&empty_home);
    }
}
