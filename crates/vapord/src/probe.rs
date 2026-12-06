//! Local best-effort usage prober for `vapord` (`POST /v1/probe`).
//!
//! - For [`ProviderKind::Antigravity`]: runs `agy usage --json` with a 10-second timeout
//!   and `AGY_CLI_DISABLE_AUTO_UPDATE=true`, parsing output via
//!   [`vapor_providers::antigravity::parse_agy_usage_json`].
//! - For [`ProviderKind::Claude`]: runs native zero-turn `/usage` probing via
//!   [`vapor_providers::claude_usage::probe_claude_usage_sync`] (10s timeout), falling
//!   back to `<home_dir>/.config/vapor/usage.json` if the native probe fails.
//! - For [`ProviderKind::Codex`]: runs native `app-server` JSON-RPC probing via
//!   [`vapor_providers::codex_rpc::probe_codex_usage_sync`] (10s timeout), falling
//!   back to `<home_dir>/.config/vapor/usage.json` if the native probe fails.

use crate::trail::Identity;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;
use tokio::task::JoinSet;
use vapor_proto::{AccountRecord, BasisPoints, ProviderKind, QuotaWindow, UsageSnapshot};
use vapor_providers::antigravity::{
    FIVE_HOUR_WINDOW_SECS, WEEKLY_WINDOW_SECS, parse_agy_usage_json,
};
use vapor_providers::claude_reset::{
    ClaudeResetCheckOutcome, check_claude_reset_via_browser, resolve_browser_token,
    resolve_browser_url,
};
use vapor_providers::claude_usage::{is_weekly_reset_candidate, probe_claude_usage_sync};
use vapor_providers::codex_rpc::probe_codex_usage_sync;

const AGY_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const NATIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const CLAUDE_BROWSER_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const CLAUDE_RESET_CACHE_TTL_OFFER_SECS: u64 = 300;
const CLAUDE_RESET_CACHE_TTL_NEGATIVE_SECS: u64 = 900;
const CLAUDE_RESET_CACHE_TTL_NOT_CONNECTED_SECS: u64 = 60;

#[derive(Debug, Clone)]
struct CachedClaudeResetCheck {
    resets_at_secs: Option<u64>,
    offer_ready: bool,
    checked_at_secs: u64,
    ttl_secs: u64,
}

fn claude_reset_cache() -> &'static Mutex<HashMap<String, CachedClaudeResetCheck>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedClaudeResetCheck>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clears any cached `vapor-browser` reset-offer verification for `account_id`
/// (e.g. immediately after a claim attempt, browser sign-in, or account removal).
pub fn invalidate_claude_reset_cache(account_id: &str) {
    if let Ok(mut guard) = claude_reset_cache().lock() {
        guard.remove(account_id);
    }
}

/// Clears cached negative (`offer_ready == false`) verification results so an explicit
/// user-initiated `POST /v1/probe` immediately re-checks `claude.ai/settings/usage`
/// (for example, right after signing in via `Connect claude.ai…`).
pub fn invalidate_negative_claude_reset_caches() {
    if let Ok(mut guard) = claude_reset_cache().lock() {
        guard.retain(|_, entry| entry.offer_ready);
    }
}

pub(crate) fn account_email_hint(account: &AccountRecord) -> Option<&str> {
    let trimmed = account.label.trim();
    if trimmed.contains('@') {
        Some(trimmed)
    } else {
        None
    }
}

/// Probes local usage for enrolled accounts and returns only the accounts whose usage
/// snapshot was updated.
pub async fn probe_local_usage(
    accounts: &[AccountRecord],
    home_dir: &Path,
    now_secs: u64,
) -> Vec<AccountRecord> {
    let agy_bin = resolve_agy_bin();
    let claude_bin = resolve_claude_bin();
    let codex_bin = resolve_codex_bin();
    probe_local_usage_with_bins(
        accounts,
        home_dir,
        now_secs,
        &agy_bin,
        &claude_bin,
        &codex_bin,
    )
    .await
}

/// Probes local usage using explicit binary paths for Antigravity, Claude, and Codex.
///
/// Per-account CLI/RPC probes run concurrently so total latency is bounded by the
/// slowest single probe rather than summing across all enrolled accounts.
pub async fn probe_local_usage_with_bins(
    accounts: &[AccountRecord],
    home_dir: &Path,
    now_secs: u64,
    agy_bin: &str,
    claude_bin: &str,
    codex_bin: &str,
) -> Vec<AccountRecord> {
    probe_observations(
        accounts, home_dir, now_secs, agy_bin, claude_bin, codex_bin, false,
    )
    .await
    .into_iter()
    .map(|(account, _)| account)
    .collect()
}

/// Only native evidence can link a reading to a billing identity. The legacy capacity
/// file remains useful to the pool but cannot bind Trail meters to a signed-in seat.
pub(crate) async fn probe_observations(
    accounts: &[AccountRecord],
    home_dir: &Path,
    now_secs: u64,
    agy_bin: &str,
    claude_bin: &str,
    codex_bin: &str,
    collect_identity: bool,
) -> Vec<(AccountRecord, Option<Identity>)> {
    if accounts.is_empty() {
        return Vec::new();
    }
    let capacity = Arc::new(load_vapor_usage_json(home_dir));
    let mut jobs = JoinSet::new();
    let agy_count = accounts
        .iter()
        .filter(|a| a.provider == ProviderKind::Antigravity)
        .count();
    for (idx, account) in accounts.iter().cloned().enumerate() {
        if account.provider == ProviderKind::Codex {
            if let Some(key) = account
                .id
                .0
                .strip_prefix(vapor_providers::managed_codex::PREFIX)
            {
                let key = key.to_owned();
                let home = home_dir.to_owned();
                jobs.spawn(async move {
                    let observed = if account.config_dir.is_none() {
                        crate::blocking::run(move || {
                            vapor_providers::managed_codex::observe(&home, &key)
                        })
                        .await
                        .ok()
                        .and_then(Result::ok)
                    } else {
                        None
                    };
                    let mut account = account;
                    let reason = observed
                        .as_ref()
                        .map_or("unavailable", |o| o.reason.as_str());
                    account.readiness =
                        vapor_providers::onboarding::managed_readiness(reason == "ready", reason);
                    let identity = observed.as_ref().and_then(|o| {
                        o.subject
                            .as_deref()
                            .and_then(|s| Identity::new(ProviderKind::Codex, s, o.plan.as_deref()))
                    });
                    account.usage = observed.and_then(|o| o.usage);
                    Some((idx, account, identity))
                });
                continue;
            }
            let effective = account
                .config_dir
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
                .unwrap_or_else(|| home_dir.join(".codex"));
            if vapor_providers::managed_codex::owns_profile(home_dir, &effective) {
                continue;
            }
        }
        let fallback = Arc::clone(&capacity);
        let bin = match account.provider {
            ProviderKind::Claude => claude_bin,
            ProviderKind::Codex => codex_bin,
            // agy usage has a single process-global login. Another pool entry may
            // refer to a different user even when both entries name this machine.
            ProviderKind::Antigravity if agy_count == 1 && account.id.0 == "antigravity:local" => {
                agy_bin
            }
            ProviderKind::Antigravity => continue,
        }
        .to_owned();
        let unique_profile = account.config_dir.as_ref().is_some_and(|dir| {
            accounts
                .iter()
                .filter(|a| a.provider == account.provider && a.config_dir.as_ref() == Some(dir))
                .count()
                == 1
        });
        jobs.spawn(async move {
            let profile = account.config_dir.as_deref().map(Path::new);
            let observed = match account.provider {
                ProviderKind::Claude => {
                    let bound = profile.filter(|p| {
                        collect_identity && unique_profile && p.is_absolute() && p.is_dir()
                    });
                    let before = match bound {
                        Some(dir) => crate::trail::claude_identity(&bin, dir).await,
                        None => None,
                    };
                    let usage =
                        probe_claude_usage_native(&bin, account.config_dir.as_deref(), now_secs)
                            .await;
                    let after = match (bound, before.as_ref(), usage.as_ref()) {
                        (Some(dir), Some(_), Some(_)) => {
                            crate::trail::claude_identity(&bin, dir).await
                        }
                        _ => None,
                    };
                    usage.map(|u| (u, before.filter(|b| Some(b) == after.as_ref())))
                }
                ProviderKind::Codex => {
                    probe_codex_usage_native(&bin, account.config_dir.as_deref(), now_secs)
                        .await
                        .map(|r| {
                            let identity = if collect_identity
                                && unique_profile
                                && profile.is_some_and(|p| p.is_absolute() && p.is_dir())
                            {
                                crate::trail::codex_identity(&r)
                            } else {
                                None
                            };
                            (r.usage, identity)
                        })
                }
                ProviderKind::Antigravity => probe_antigravity_usage(&bin, now_secs).await,
            };
            let result = observed.or_else(|| {
                extract_capacity_usage(fallback.as_ref().as_ref()?, &account, now_secs)
                    .map(|u| (u, None))
            });
            let (mut usage, identity) = result?;
            if account.provider == ProviderKind::Claude {
                usage.earned_reset_available =
                    verify_claude_reset_offer(&account, &usage, now_secs).await;
            }
            let mut account = account;
            account.usage = Some(usage);
            Some((idx, account, identity))
        });
    }
    let mut observations = Vec::new();
    while let Some(job) = jobs.join_next().await {
        if let Ok(Some(item)) = job {
            observations.push(item);
        }
    }
    observations.sort_by_key(|(idx, _, _)| *idx);
    observations.into_iter().map(|(_, a, i)| (a, i)).collect()
}

pub(crate) fn resolve_agy_bin() -> String {
    for key in ["VAPOR_AGY_BIN", "OH_AGY_BIN"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "agy".to_string()
}

pub(crate) fn resolve_claude_bin() -> String {
    if let Ok(val) = std::env::var("VAPOR_CLAUDE_BIN") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "claude".to_string()
}

pub(crate) fn resolve_codex_bin() -> String {
    if let Ok(val) = std::env::var("VAPOR_CODEX_BIN") {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "codex".to_string()
}

async fn probe_claude_usage_native(
    claude_bin: &str,
    config_dir: Option<&str>,
    now_secs: u64,
) -> Option<UsageSnapshot> {
    let bin = claude_bin.to_string();
    let cfg = config_dir.map(PathBuf::from);
    crate::blocking::run(move || {
        probe_claude_usage_sync(&bin, cfg.as_deref(), now_secs, NATIVE_PROBE_TIMEOUT)
    })
    .await
    .ok()?
    .ok()
    .map(|report| {
        let mut usage = report.snapshot;
        if let Some(weekly) = report.fable_weekly {
            usage.groups.push(vapor_proto::QuotaGroup {
                name: "fable".into(),
                models: Vec::new(),
                five_hour: None,
                weekly: Some(weekly),
            });
        }
        usage
    })
}

async fn verify_claude_reset_offer(
    account: &AccountRecord,
    snapshot: &UsageSnapshot,
    now_secs: u64,
) -> bool {
    if !is_weekly_reset_candidate(snapshot, now_secs) {
        return false;
    }

    let resets_at = snapshot.weekly.as_ref().and_then(|w| w.resets_at_secs);
    if let Ok(guard) = claude_reset_cache().lock()
        && let Some(entry) = guard.get(&account.id.0)
        && entry.resets_at_secs == resets_at
        && now_secs.saturating_sub(entry.checked_at_secs) < entry.ttl_secs
    {
        return entry.offer_ready;
    }

    let browser_url = resolve_browser_url();
    let browser_token = resolve_browser_token();
    let profile = account.id.0.clone();
    let expected_email = account_email_hint(account).map(str::to_string);

    let outcome = crate::blocking::run(move || {
        check_claude_reset_via_browser(
            &browser_url,
            browser_token.as_deref(),
            &profile,
            expected_email.as_deref(),
            CLAUDE_BROWSER_CHECK_TIMEOUT,
        )
    })
    .await
    .unwrap_or_else(|_| ClaudeResetCheckOutcome::Unavailable {
        reason: "claude reset verification task panicked".to_string(),
    });

    let (offer_ready, ttl_secs) = match outcome {
        ClaudeResetCheckOutcome::OfferReady { .. } => (true, CLAUDE_RESET_CACHE_TTL_OFFER_SECS),
        ClaudeResetCheckOutcome::NotOffered { .. }
        | ClaudeResetCheckOutcome::NeedsSignIn { .. } => {
            (false, CLAUDE_RESET_CACHE_TTL_NEGATIVE_SECS)
        }
        ClaudeResetCheckOutcome::NotConnected => (false, CLAUDE_RESET_CACHE_TTL_NOT_CONNECTED_SECS),
        ClaudeResetCheckOutcome::Unavailable { .. } => {
            return false;
        }
    };

    if let Ok(mut guard) = claude_reset_cache().lock() {
        guard.insert(
            account.id.0.clone(),
            CachedClaudeResetCheck {
                resets_at_secs: resets_at,
                offer_ready,
                checked_at_secs: now_secs,
                ttl_secs,
            },
        );
    }

    offer_ready
}

async fn probe_codex_usage_native(
    codex_bin: &str,
    config_dir: Option<&str>,
    now_secs: u64,
) -> Option<vapor_providers::codex_rpc::CodexRateLimitsReading> {
    let bin = codex_bin.to_string();
    let cfg = config_dir.map(PathBuf::from);
    crate::blocking::run(move || {
        probe_codex_usage_sync(&bin, cfg.as_deref(), now_secs, NATIVE_PROBE_TIMEOUT)
    })
    .await
    .ok()?
    .ok()
}

async fn probe_antigravity_usage(
    agy_bin: &str,
    now_secs: u64,
) -> Option<(UsageSnapshot, Option<Identity>)> {
    let mut cmd = Command::new(agy_bin);
    cmd.args(["usage", "--json"])
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let output = tokio::time::timeout(AGY_PROBE_TIMEOUT, cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let usage = parse_agy_usage_json(stdout.trim(), now_secs).ok()?;
    Some((usage, crate::trail::agy_identity(&stdout)))
}

fn load_vapor_usage_json(home_dir: &Path) -> Option<Value> {
    let path = home_dir.join(".config").join("vapor").join("usage.json");
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn extract_capacity_usage(
    root: &Value,
    account: &AccountRecord,
    now_secs: u64,
) -> Option<UsageSnapshot> {
    let provider_key = account.provider.as_str();
    let observed_at = root
        .get("checkedAt")
        .or_else(|| root.get("checked_at"))
        .or_else(|| root.get("observed_at_secs"))
        .and_then(parse_timestamp_secs)
        .unwrap_or(now_secs);

    let mut entries: Vec<(Option<&str>, &Value)> = Vec::new();

    if let Some(provider_obj) = root
        .get("providers")
        .and_then(|p| p.get(provider_key))
        .or_else(|| root.get(provider_key))
        && let Some(accts) = provider_obj.get("accounts")
    {
        collect_account_entries(accts, &mut entries);
    }

    if let Some(accts) = root.get("accounts") {
        collect_account_entries(accts, &mut entries);
    }

    let matched = entries
        .into_iter()
        .find(|(key_hint, entry)| entry_matches_account(*key_hint, entry, account))?;

    parse_capacity_entry_usage(matched.1, observed_at)
}

fn collect_account_entries<'a>(val: &'a Value, out: &mut Vec<(Option<&'a str>, &'a Value)>) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                if item.is_object() {
                    out.push((None, item));
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if v.is_object() {
                    out.push((Some(k.as_str()), v));
                }
            }
        }
        _ => {}
    }
}

fn entry_matches_account(key_hint: Option<&str>, entry: &Value, account: &AccountRecord) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };

    if let Some(prov) = obj.get("provider").and_then(Value::as_str)
        && !prov.eq_ignore_ascii_case(account.provider.as_str())
    {
        return false;
    }

    let id_full = account.id.0.as_str();
    let id_stripped = id_full
        .split_once(':')
        .map(|(_, rest)| rest)
        .unwrap_or(id_full);
    let label = account.label.as_str();

    let dir_hash = account.config_dir.as_deref().and_then(|dir| {
        let p = Path::new(dir);
        let name = p.file_name().and_then(|n| n.to_str());
        match name {
            Some("config" | "home") => p
                .parent()
                .and_then(|par| par.file_name())
                .and_then(|n| n.to_str()),
            other => other,
        }
    });

    let mut account_keys: Vec<&str> = vec![id_full, id_stripped, label];
    if let Some(hash) = dir_hash {
        account_keys.push(hash);
    }

    let mut entry_keys: Vec<&str> = Vec::new();
    if let Some(k) = key_hint {
        entry_keys.push(k);
    }
    for field in [
        "id",
        "accountId",
        "account_id",
        "label",
        "name",
        "email",
        "profileKey",
        "profile_key",
    ] {
        if let Some(s) = obj.get(field).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                entry_keys.push(trimmed);
            }
        }
    }

    for ak in &account_keys {
        for ek in &entry_keys {
            if ak.eq_ignore_ascii_case(ek) {
                return true;
            }
        }
    }

    false
}

fn parse_capacity_entry_usage(entry: &Value, observed_at_secs: u64) -> Option<UsageSnapshot> {
    let obj = entry.as_object()?;

    let mut five_hour = [
        "five_hour",
        "fiveHour",
        "5h",
        "window5h",
        "shortWindow",
        "short_window",
    ]
    .into_iter()
    .find_map(|k| obj.get(k))
    .and_then(|v| parse_window_object(v, FIVE_HOUR_WINDOW_SECS));

    let mut weekly = [
        "weekly",
        "seven_day",
        "sevenDay",
        "7d",
        "window7d",
        "longWindow",
        "long_window",
    ]
    .into_iter()
    .find_map(|k| obj.get(k))
    .and_then(|v| parse_window_object(v, WEEKLY_WINDOW_SECS));

    if five_hour.is_none()
        && let Some(used) = [
            "fiveHourUsedPercent",
            "five_hour_used_percent",
            "five_hour_percent",
            "usedPercent5h",
            "used_percent_5h",
            "pct5h",
        ]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(parse_percent_to_bps)
    {
        let resets_at_secs = [
            "fiveHourResetAt",
            "five_hour_reset_at",
            "fiveHourResetsAt",
            "resetAt5h",
            "resets_at_5h",
        ]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(parse_timestamp_secs);
        five_hour = Some(QuotaWindow {
            used,
            resets_at_secs,
            window_secs: FIVE_HOUR_WINDOW_SECS,
        });
    }

    if weekly.is_none()
        && let Some(used) = [
            "weeklyUsedPercent",
            "weekly_used_percent",
            "weekly_percent",
            "sevenDayUsedPercent",
            "seven_day_used_percent",
            "usedPercent7d",
            "used_percent_7d",
            "pct7d",
        ]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(parse_percent_to_bps)
    {
        let resets_at_secs = [
            "weeklyResetAt",
            "weekly_reset_at",
            "sevenDayResetAt",
            "seven_day_reset_at",
            "resetAt7d",
            "resets_at_7d",
        ]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(parse_timestamp_secs);
        weekly = Some(QuotaWindow {
            used,
            resets_at_secs,
            window_secs: WEEKLY_WINDOW_SECS,
        });
    }

    // Fallback: single-window shape (e.g., account with usedPercent + resetAt + windowSeconds).
    if five_hour.is_none()
        && weekly.is_none()
        && let Some(used) = ["usedPercent", "used_percent", "utilization", "percent"]
            .into_iter()
            .find_map(|k| obj.get(k))
            .and_then(parse_percent_to_bps)
    {
        let resets_at_secs = [
            "resetAt",
            "resetsAt",
            "reset_at",
            "resets_at",
            "resets_at_secs",
        ]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(parse_timestamp_secs);
        let window_secs = ["windowSeconds", "window_secs", "windowSecs"]
            .into_iter()
            .find_map(|k| obj.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(FIVE_HOUR_WINDOW_SECS);
        let win = QuotaWindow {
            used,
            resets_at_secs,
            window_secs,
        };
        if window_secs >= 86_400 {
            weekly = Some(win);
        } else {
            five_hour = Some(win);
        }
    }

    if five_hour.is_none() && weekly.is_none() {
        return None;
    }

    let earned_reset_available = obj
        .get("earned_reset_available")
        .or_else(|| obj.get("earnedResetAvailable"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Some(UsageSnapshot {
        observed_at_secs,
        five_hour,
        weekly,
        groups: Vec::new(),
        earned_reset_available,
    })
}

fn parse_window_object(val: &Value, default_window_secs: u64) -> Option<QuotaWindow> {
    let obj = val.as_object()?;
    let used = if let Some(bps) = obj.get("used_bps").and_then(Value::as_u64) {
        BasisPoints(bps.min(10_000) as u16)
    } else if let Some(pct) = ["usedPercent", "used_percent", "percent", "utilization"]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(parse_percent_to_bps)
    {
        pct
    } else if let Some(rem_pct) = ["remainingPercent", "remaining_percent"]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    {
        percent_to_bps(100.0 - rem_pct.clamp(0.0, 100.0))
    } else if let Some(frac) = obj
        .get("used_fraction")
        .or_else(|| obj.get("usedFraction"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    {
        percent_to_bps(frac.clamp(0.0, 1.0) * 100.0)
    } else {
        let rem = obj
            .get("remaining_fraction")
            .or_else(|| obj.get("remainingFraction"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())?;
        percent_to_bps((1.0 - rem.clamp(0.0, 1.0)) * 100.0)
    };

    let resets_at_secs = [
        "resetAt",
        "resetsAt",
        "reset_at",
        "resets_at",
        "resets_at_secs",
        "reset_time",
        "resetTime",
    ]
    .into_iter()
    .find_map(|k| obj.get(k))
    .and_then(parse_timestamp_secs);

    let window_secs = ["windowSeconds", "window_secs", "windowSecs"]
        .into_iter()
        .find_map(|k| obj.get(k))
        .and_then(Value::as_u64)
        .unwrap_or(default_window_secs);

    Some(QuotaWindow {
        used,
        resets_at_secs,
        window_secs,
    })
}

fn parse_percent_to_bps(val: &Value) -> Option<BasisPoints> {
    let n = val.as_f64()?;
    if !n.is_finite() {
        return None;
    }
    Some(percent_to_bps(n))
}

fn percent_to_bps(pct: f64) -> BasisPoints {
    let clamped = pct.clamp(0.0, 100.0);
    let bps = (clamped * 100.0).round() as u16;
    BasisPoints(bps.min(10_000))
}

fn parse_timestamp_secs(val: &Value) -> Option<u64> {
    if let Some(n) = val.as_u64() {
        return Some(if n > 10_000_000_000 { n / 1_000 } else { n });
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<u64>() {
            return Some(if n > 10_000_000_000 { n / 1_000 } else { n });
        }
        return parse_rfc3339_to_unix_secs(trimmed);
    }
    None
}

fn parse_rfc3339_to_unix_secs(input: &str) -> Option<u64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }

    let year: i64 = input[0..4].parse().ok()?;
    let month: u32 = input[5..7].parse().ok()?;
    let day: u32 = input[8..10].parse().ok()?;
    let hour: u32 = input[11..13].parse().ok()?;
    let minute: u32 = input[14..16].parse().ok()?;
    let second: u32 = input[17..19].parse().ok()?;

    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }

    let mut idx = 19;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
    }

    let tz = &input[idx..];
    let offset_secs: i64 = if tz.eq_ignore_ascii_case("Z") {
        0
    } else if tz.len() == 6
        && (tz.starts_with('+') || tz.starts_with('-'))
        && tz.as_bytes()[3] == b':'
    {
        let sign = if tz.starts_with('+') { 1i64 } else { -1i64 };
        let tz_h: i64 = tz[1..3].parse().ok()?;
        let tz_m: i64 = tz[4..6].parse().ok()?;
        if tz_h > 23 || tz_m > 59 {
            return None;
        }
        sign * (tz_h * 3600 + tz_m * 60)
    } else {
        return None;
    };

    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m_adj = (month as i64) + if month > 2 { -3 } else { 9 };
    let doy = (153 * m_adj + 2) / 5 + (day as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;

    let secs = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3600 + (minute as i64) * 60 + (second as i64))?
        .checked_sub(offset_secs)?;
    u64::try_from(secs).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use vapor_proto::{AccountId, AccountReadiness, HostId};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-probe-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn sample_account(id: &str, label: &str, provider: ProviderKind) -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: label.to_string(),
            provider,
            host_id: None,
            pinned_host: None,
            config_dir: None,
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: provider != ProviderKind::Antigravity,
        }
    }

    #[tokio::test]
    async fn probes_claude_and_codex_from_vapor_usage_json() {
        let home = unique_temp_dir("capacity");
        let vapor_cfg = home.join(".config/vapor");
        fs::create_dir_all(&vapor_cfg).unwrap();
        fs::write(
            vapor_cfg.join("usage.json"),
            r#"{
                "checkedAt": 1700000000000,
                "providers": {
                    "claude": {
                        "accounts": [
                            {
                                "id": "hraness",
                                "five_hour": { "usedPercent": 32.5, "resetAt": 1700003600 },
                                "weekly": { "usedPercent": 64.0, "resetAt": "2026-12-10T00:00:00Z" }
                            }
                        ]
                    },
                    "codex": {
                        "accounts": [
                            {
                                "id": "team-codex",
                                "label": "team-codex",
                                "usedPercent": 45.0,
                                "resetAt": 1700010000,
                                "windowSeconds": 18000
                            }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();

        let accounts = vec![
            sample_account("claude:hraness", "hraness", ProviderKind::Claude),
            sample_account("codex:team-codex", "team-codex", ProviderKind::Codex),
            sample_account("codex:unknown", "unknown", ProviderKind::Codex),
        ];

        let updated = probe_local_usage_with_bins(
            &accounts,
            &home,
            1_700_000_050,
            "nonexistent-agy",
            "nonexistent-claude",
            "nonexistent-codex",
        )
        .await;
        assert_eq!(updated.len(), 2);

        let claude = updated
            .iter()
            .find(|a| a.id == AccountId("claude:hraness".to_string()))
            .expect("updated claude");
        let claude_usage = claude.usage.as_ref().expect("claude usage");
        assert_eq!(claude_usage.observed_at_secs, 1_700_000_000);
        assert_eq!(
            claude_usage.five_hour.as_ref().unwrap().used,
            BasisPoints(3_250)
        );
        assert_eq!(
            claude_usage.five_hour.as_ref().unwrap().resets_at_secs,
            Some(1_700_003_600)
        );
        assert_eq!(
            claude_usage.weekly.as_ref().unwrap().used,
            BasisPoints(6_400)
        );
        assert!(
            claude_usage
                .weekly
                .as_ref()
                .unwrap()
                .resets_at_secs
                .is_some()
        );

        let codex = updated
            .iter()
            .find(|a| a.id == AccountId("codex:team-codex".to_string()))
            .expect("updated codex");
        let codex_usage = codex.usage.as_ref().expect("codex usage");
        assert_eq!(
            codex_usage.five_hour.as_ref().unwrap().used,
            BasisPoints(4_500)
        );
        assert_eq!(
            codex_usage.five_hour.as_ref().unwrap().resets_at_secs,
            Some(1_700_010_000)
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn missing_or_invalid_capacity_json_is_non_fatal() {
        let home = unique_temp_dir("missing-capacity");
        let accounts = vec![sample_account("claude:a", "a", ProviderKind::Claude)];
        let updated = probe_local_usage_with_bins(
            &accounts,
            &home,
            100,
            "nonexistent-agy",
            "nonexistent-claude",
            "nonexistent-codex",
        )
        .await;
        assert!(updated.is_empty());

        let vapor_cfg = home.join(".config/vapor");
        fs::create_dir_all(&vapor_cfg).unwrap();
        fs::write(vapor_cfg.join("usage.json"), "not json").unwrap();
        let updated = probe_local_usage_with_bins(
            &accounts,
            &home,
            100,
            "nonexistent-agy",
            "nonexistent-claude",
            "nonexistent-codex",
        )
        .await;
        assert!(updated.is_empty());

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_global_agy_meter_cannot_be_copied_to_multiple_accounts() {
        use std::os::unix::fs::PermissionsExt;
        let home = unique_temp_dir("ambiguous-agy");
        let script = home.join("agy");
        fs::write(&script, "#!/bin/sh\necho '{\"buckets\":[{\"id\":\"gemini-weekly\",\"remaining_fraction\":0.5}]}'").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let accounts = [
            sample_account("antigravity:local", "local", ProviderKind::Antigravity),
            sample_account("antigravity:other", "other", ProviderKind::Antigravity),
        ];
        assert!(
            probe_local_usage_with_bins(
                &accounts,
                &home,
                7,
                script.to_str().unwrap(),
                "missing",
                "missing"
            )
            .await
            .is_empty()
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probes_antigravity_via_agy_usage_json() {
        use std::os::unix::fs::PermissionsExt;

        let home = unique_temp_dir("agy-probe");
        let script = home.join("fake-agy");
        fs::write(
            &script,
            r#"#!/bin/sh
if [ "$1" = "usage" ] && [ "$2" = "--json" ] && [ "$AGY_CLI_DISABLE_AUTO_UPDATE" = "true" ]; then
  printf '{"buckets":[{"id":"gemini-5h","remaining_fraction":0.75,"reset_time":1700005000},{"id":"gemini-weekly","remaining_fraction":0.5,"reset_time":1700500000}]}'
  exit 0
fi
exit 1
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let mut agy = sample_account(
            "antigravity:local",
            "Antigravity (local)",
            ProviderKind::Antigravity,
        );
        agy.pinned_host = Some(HostId("local".to_string()));

        let updated = probe_local_usage_with_bins(
            &[agy],
            &home,
            1_700_000_123,
            script.to_str().unwrap(),
            "nonexistent-claude",
            "nonexistent-codex",
        )
        .await;
        assert_eq!(updated.len(), 1);
        let usage = updated[0].usage.as_ref().expect("agy usage");
        assert_eq!(usage.observed_at_secs, 1_700_000_123);
        assert_eq!(usage.five_hour.as_ref().unwrap().used, BasisPoints(2_500));
        assert_eq!(usage.weekly.as_ref().unwrap().used, BasisPoints(5_000));

        let _ = fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn daemon_state_probe_upserts_persists_and_broadcasts() {
        use crate::state::{DaemonState, load_snapshot};
        use vapor_core::RoutingPolicy;
        use vapor_proto::PoolEvent;

        let home = unique_temp_dir("state-probe");
        let vapor_cfg = home.join(".config/vapor");
        fs::create_dir_all(&vapor_cfg).unwrap();
        fs::write(
            vapor_cfg.join("usage.json"),
            r#"{
                "providers": {
                    "codex": {
                        "accounts": [
                            { "id": "work", "usedPercent": 20.0, "resetAt": 1700020000, "windowSeconds": 18000 }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();

        let state_path = home.join("pool.json");
        let state = DaemonState::new(RoutingPolicy::default(), Some(state_path.clone()), None);
        state
            .upsert_account(sample_account("codex:work", "work", ProviderKind::Codex))
            .await
            .unwrap();

        let mut rx = state.subscribe();
        let snapshot = state
            .probe_local_usage_with_home_and_bins(
                &home,
                "nonexistent-agy",
                "nonexistent-claude",
                "nonexistent-codex",
            )
            .await
            .unwrap();

        let updated = snapshot
            .accounts
            .iter()
            .find(|a| a.id == AccountId("codex:work".to_string()))
            .expect("codex:work in snapshot");
        assert_eq!(
            updated
                .usage
                .as_ref()
                .unwrap()
                .five_hour
                .as_ref()
                .unwrap()
                .used,
            BasisPoints(2_000)
        );

        let event = rx.try_recv().expect("AccountUpdated broadcast");
        match event {
            PoolEvent::AccountUpdated(rec) => {
                assert_eq!(rec.id, AccountId("codex:work".to_string()));
                assert_eq!(
                    rec.usage.as_ref().unwrap().five_hour.as_ref().unwrap().used,
                    BasisPoints(2_000)
                );
            }
            other => panic!("expected AccountUpdated, got {other:?}"),
        }

        let obs_event = rx.try_recv().expect("UsageObserved broadcast");
        match obs_event {
            PoolEvent::UsageObserved {
                account_id,
                provider,
                usage,
            } => {
                assert_eq!(account_id, AccountId("codex:work".to_string()));
                assert_eq!(provider, ProviderKind::Codex);
                assert_eq!(usage.five_hour.as_ref().unwrap().used, BasisPoints(2_000));
            }
            other => panic!("expected UsageObserved, got {other:?}"),
        }

        let persisted = load_snapshot(&state_path).expect("load persisted pool.json");
        assert_eq!(
            persisted.accounts[0]
                .usage
                .as_ref()
                .unwrap()
                .five_hour
                .as_ref()
                .unwrap()
                .used,
            BasisPoints(2_000)
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probes_native_claude_and_codex_with_json_fallback() {
        use std::os::unix::fs::PermissionsExt;

        let home = unique_temp_dir("native-probe");
        let vapor_cfg = home.join(".config/vapor");
        fs::create_dir_all(&vapor_cfg).unwrap();
        // Fallback usage.json has different percentages so we can distinguish native vs fallback.
        fs::write(
            vapor_cfg.join("usage.json"),
            r#"{
                "providers": {
                    "claude": {
                        "accounts": [
                            { "id": "native-c", "five_hour": { "usedPercent": 99.0 } }
                        ]
                    },
                    "codex": {
                        "accounts": [
                            { "id": "fallback-x", "five_hour": { "usedPercent": 88.0 } }
                        ]
                    }
                }
            }"#,
        )
        .unwrap();

        let fake_claude = home.join("fake-claude");
        fs::write(
            &fake_claude,
            r#"#!/bin/sh
printf '{"type":"result","subtype":"success","num_turns":0,"total_cost_usd":0,"result":"Current session: 42%% used (resets 4pm)\\nCurrent week (all models): 71%% used (resets Dec 10, 12pm)"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();

        let fake_codex = home.join("fake-codex");
        fs::write(
            &fake_codex,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":1,"result":{"userAgent":"mock-codex"}}\n'
      ;;
    *'"id":2'*)
      printf '{"id":2,"result":{"account":{"type":"chatgpt","accountId":"acct-1","email":"u@example.com"}}}\n'
      ;;
    *'"id":3'*)
      printf '{"id":3,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"primary":{"usedPercent":15.5,"resetsAt":1700010000,"windowDurationMins":300},"secondary":{"usedPercent":30.0,"resetsAt":1700500000,"windowDurationMins":10080}}}}\n'
      ;;
    *'"id":4'*)
      printf '{"id":4,"result":{"account":{"type":"chatgpt","accountId":"acct-1","email":"u@example.com"}}}\n'
      ;;
  esac
done
"#,
        )
        .unwrap();
        fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();

        let accounts = vec![
            sample_account("claude:native-c", "native-c", ProviderKind::Claude),
            sample_account("codex:native-x", "native-x", ProviderKind::Codex),
        ];

        // 1. Native Claude and Codex succeed and take precedence over usage.json.
        let updated = probe_local_usage_with_bins(
            &accounts,
            &home,
            1_700_000_000,
            "nonexistent-agy",
            fake_claude.to_str().unwrap(),
            fake_codex.to_str().unwrap(),
        )
        .await;
        assert_eq!(updated.len(), 2);

        let claude = updated
            .iter()
            .find(|a| a.id == AccountId("claude:native-c".to_string()))
            .unwrap();
        assert_eq!(
            claude
                .usage
                .as_ref()
                .unwrap()
                .five_hour
                .as_ref()
                .unwrap()
                .used,
            BasisPoints(4_200)
        );
        assert_eq!(
            claude.usage.as_ref().unwrap().weekly.as_ref().unwrap().used,
            BasisPoints(7_100)
        );

        let codex = updated
            .iter()
            .find(|a| a.id == AccountId("codex:native-x".to_string()))
            .unwrap();
        assert_eq!(
            codex
                .usage
                .as_ref()
                .unwrap()
                .five_hour
                .as_ref()
                .unwrap()
                .used,
            BasisPoints(1_550)
        );
        assert_eq!(
            codex.usage.as_ref().unwrap().weekly.as_ref().unwrap().used,
            BasisPoints(3_000)
        );

        // 2. When codex binary is missing, gracefully falls back to usage.json.
        let fallback_accounts = vec![sample_account(
            "codex:fallback-x",
            "fallback-x",
            ProviderKind::Codex,
        )];
        let fallback = probe_local_usage_with_bins(
            &fallback_accounts,
            &home,
            1_700_000_000,
            "nonexistent-agy",
            "nonexistent-claude",
            "nonexistent-codex",
        )
        .await;
        assert_eq!(fallback.len(), 1);
        assert_eq!(
            fallback[0]
                .usage
                .as_ref()
                .unwrap()
                .five_hour
                .as_ref()
                .unwrap()
                .used,
            BasisPoints(8_800)
        );

        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probes_multiple_accounts_concurrently() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let home = unique_temp_dir("concurrent-probe");
        let slow_claude = home.join("slow-claude");
        fs::write(
            &slow_claude,
            r#"#!/bin/sh
sleep 0.15
printf '{"type":"result","subtype":"success","num_turns":0,"total_cost_usd":0,"result":"Current session: 25%% used (resets 4pm)\\nCurrent week (all models): 50%% used (resets Dec 10, 12pm)"}'
"#,
        )
        .unwrap();
        fs::set_permissions(&slow_claude, fs::Permissions::from_mode(0o755)).unwrap();

        let accounts: Vec<AccountRecord> = (0..6)
            .map(|i| {
                sample_account(
                    &format!("claude:acct-{i}"),
                    &format!("acct-{i}"),
                    ProviderKind::Claude,
                )
            })
            .collect();

        let started = Instant::now();
        let updated = probe_local_usage_with_bins(
            &accounts,
            &home,
            1_700_000_000,
            "nonexistent-agy",
            slow_claude.to_str().unwrap(),
            "nonexistent-codex",
        )
        .await;
        let elapsed = started.elapsed();

        assert_eq!(updated.len(), 6);
        for (i, acc) in updated.iter().enumerate() {
            assert_eq!(acc.id, AccountId(format!("claude:acct-{i}")));
        }
        // Sequential probing would take >= 2.1s (6 * 0.35s); concurrent probing completes well under 1.5s.
        assert!(
            elapsed < Duration::from_millis(1500),
            "expected concurrent probing under 1.5s, took {elapsed:?}"
        );

        let _ = fs::remove_dir_all(&home);
    }
}
