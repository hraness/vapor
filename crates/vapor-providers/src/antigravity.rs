//! First-class Antigravity (`agy`) provider adapter for Vapor.
//!
//! Handles model catalog parsing, `agy usage --json` quota snapshots,
//! title-command status callbacks (storing only SHA-256 email digests),
//! `transcript.jsonl` tail error classification, ACP public-turn extraction,
//! and `ProviderAdapter` spawn/handoff construction.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use vapor_core::{OscStatus, ProviderAdapter, SpawnSpec};
use vapor_proto::{
    AccountRecord, BasisPoints, HandoffBundle, ProviderKind, PublicTurn, QuotaGroup, QuotaWindow,
    SessionId, UsageSnapshot,
};

/// Maximum number of models returned by [`parse_agy_models`].
pub const MAX_ANTIGRAVITY_MODELS: usize = 256;

/// Rolling 5-hour quota window length in seconds.
pub const FIVE_HOUR_WINDOW_SECS: u64 = 5 * 60 * 60;

/// Rolling 7-day (weekly) quota window length in seconds.
pub const WEEKLY_WINDOW_SECS: u64 = 7 * 24 * 60 * 60;

const MAX_CONTINUATION_TAIL_CHARS: usize = 4_000;

pub(crate) const QUOTA_ERROR_PATTERNS: &[&str] = &[
    "quota exceeded",
    "quota for this model",
    "exhausted your quota",
    "usage limit",
    "quota has been exhausted",
    "quota will reset",
    "resource_exhausted (code 429)",
];

pub(crate) const TRANSIENT_ERROR_PATTERNS: &[&str] = &[
    "the stream was interrupted.",
    "unavailable (code 503)",
    "internal (code 500)",
    "deadline exceeded",
    "connection reset by peer",
    "stream idle timeout",
];

const PRIVATE_TRANSCRIPT_MARKERS: &[&str] = &[
    ".gemini/antigravity-cli/brain",
    ".system_generated/logs",
    "transcript_full.jsonl",
    "transcript.jsonl",
];

/// A model entry parsed from tab-separated `agy models` output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AntigravityModel {
    pub id: String,
    pub label: String,
}

/// Parses tab-separated `id\tlabel` lines from `agy models`, capped at 256 entries.
pub fn parse_agy_models(output: &str) -> Vec<AntigravityModel> {
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();

    for raw_line in output.lines() {
        if models.len() >= MAX_ANTIGRAVITY_MODELS {
            break;
        }
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let Some((raw_id, raw_rest)) = line.split_once('\t') else {
            continue;
        };
        let id = raw_id.trim();
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        let raw_label = raw_rest.split('\t').next().unwrap_or("").trim();
        let label = if raw_label.is_empty() {
            id.to_string()
        } else {
            raw_label.to_string()
        };
        models.push(AntigravityModel {
            id: id.to_string(),
            label,
        });
    }

    models
}

/// Parses `agy usage --json` output into a canonical [`UsageSnapshot`].
///
/// Unwraps `{"command": {"data": ...}}` and `{"data": ...}` envelopes when
/// present. Supports bucket lists under `"buckets"`, `"groups"`, `"quotas"`,
/// top-level arrays, or maps keyed by bucket name (e.g., `gemini-5h`,
/// `gemini-weekly`, `3p-5h`, `3p-weekly`). Extracts model names from `"models"`
/// arrays and from `"Models within this group: ..."` descriptions.
pub fn parse_agy_usage_json(json: &str, now_secs: u64) -> Result<UsageSnapshot, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|e| format!("invalid agy usage JSON: {e}"))?;

    let payload = root
        .get("command")
        .and_then(|c| c.get("data"))
        .filter(|v| !v.is_null())
        .or_else(|| root.get("data").filter(|v| !v.is_null()))
        .unwrap_or(&root);

    let earned_reset_available = payload
        .get("earned_reset_available")
        .or_else(|| payload.get("earnedResetAvailable"))
        .or_else(|| root.get("earned_reset_available"))
        .or_else(|| root.get("earnedResetAvailable"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut groups_by_name: BTreeMap<String, QuotaGroup> = BTreeMap::new();
    let mut saw_container = false;

    if let Some(arr) = payload.as_array() {
        saw_container = true;
        for item in arr {
            ingest_usage_entry(None, item, &mut groups_by_name)?;
        }
    } else if let Some(obj) = payload.as_object() {
        for key in ["buckets", "groups", "quotas"] {
            if let Some(val) = obj.get(key) {
                saw_container = true;
                if let Some(arr) = val.as_array() {
                    for item in arr {
                        ingest_usage_entry(None, item, &mut groups_by_name)?;
                    }
                } else if let Some(map) = val.as_object() {
                    for (entry_key, item) in map {
                        ingest_usage_entry(Some(entry_key), item, &mut groups_by_name)?;
                    }
                } else {
                    return Err(format!("usage field `{key}` must be an array or object"));
                }
            }
        }

        // Fallback: top-level map of bucket-name -> bucket-object (e.g. {"gemini-5h": {...}})
        if !saw_container {
            let mut matched_bucket_map = false;
            for (entry_key, item) in obj {
                if item.is_object() && looks_like_bucket_object(item) {
                    matched_bucket_map = true;
                    ingest_usage_entry(Some(entry_key), item, &mut groups_by_name)?;
                }
            }
            if matched_bucket_map {
                saw_container = true;
            }
        }
    } else {
        return Err("agy usage JSON must be an object or array".to_string());
    }

    if !saw_container {
        return Err("agy usage JSON missing quota buckets or groups".to_string());
    }

    let groups: Vec<QuotaGroup> = groups_by_name.into_values().collect();
    let five_hour = most_constrained_window(groups.iter().filter_map(|g| g.five_hour.as_ref()));
    let weekly = most_constrained_window(groups.iter().filter_map(|g| g.weekly.as_ref()));

    Ok(UsageSnapshot {
        observed_at_secs: now_secs,
        five_hour,
        weekly,
        groups,
        earned_reset_available,
    })
}

fn looks_like_bucket_object(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    obj.contains_key("remaining_fraction")
        || obj.contains_key("remainingFraction")
        || obj.contains_key("used_fraction")
        || obj.contains_key("usedFraction")
        || obj.contains_key("five_hour")
        || obj.contains_key("weekly")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowKind {
    FiveHour,
    Weekly,
}

fn classify_bucket_name(raw: &str) -> (String, WindowKind) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();

    for suffix in ["-5h", "_5h", "-5hour", "_5hour", "-5-hour"] {
        if lower.ends_with(suffix) {
            let prefix = &trimmed[..trimmed.len() - suffix.len()];
            let name = if prefix.is_empty() { "default" } else { prefix };
            return (name.to_string(), WindowKind::FiveHour);
        }
    }
    for suffix in ["-weekly", "_weekly", "-7d", "_7d", "-week", "_week"] {
        if lower.ends_with(suffix) {
            let prefix = &trimmed[..trimmed.len() - suffix.len()];
            let name = if prefix.is_empty() { "default" } else { prefix };
            return (name.to_string(), WindowKind::Weekly);
        }
    }

    (trimmed.to_string(), WindowKind::FiveHour)
}

fn ingest_usage_entry(
    key_hint: Option<&str>,
    item: &Value,
    groups: &mut BTreeMap<String, QuotaGroup>,
) -> Result<(), String> {
    let obj = item
        .as_object()
        .ok_or_else(|| "quota bucket entry must be a JSON object".to_string())?;

    let raw_name = obj
        .get("id")
        .or_else(|| obj.get("bucket"))
        .or_else(|| obj.get("name"))
        .or_else(|| obj.get("quota_id"))
        .or_else(|| obj.get("label"))
        .and_then(Value::as_str)
        .or(key_hint)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "quota bucket missing identifier".to_string())?;

    // Nested group form: { "name": "Gemini Models", "models": [...], "buckets": [ { "id": "gemini-weekly", ... }, ... ] }
    if let Some(nested_buckets) = obj.get("buckets").and_then(Value::as_array) {
        let parent_models = extract_models_from_entry(obj);
        for bucket in nested_buckets {
            ingest_usage_entry(Some(raw_name), bucket, groups)?;
            if !parent_models.is_empty()
                && let Some(bucket_obj) = bucket.as_object()
            {
                let bucket_raw_name = bucket_obj
                    .get("id")
                    .or_else(|| bucket_obj.get("bucket"))
                    .or_else(|| bucket_obj.get("name"))
                    .or_else(|| bucket_obj.get("quota_id"))
                    .or_else(|| bucket_obj.get("label"))
                    .and_then(Value::as_str)
                    .or(Some(raw_name))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(bname) = bucket_raw_name {
                    let (group_name, _) = classify_bucket_name(bname);
                    if let Some(entry) = groups.get_mut(&group_name) {
                        merge_models(entry, parent_models.clone());
                    }
                }
            }
        }
        return Ok(());
    }

    // Pre-grouped form: { "name": "gemini", "models": [...], "five_hour": {...}, "weekly": {...} }
    if obj.contains_key("five_hour") || obj.contains_key("weekly") {
        let entry = groups
            .entry(raw_name.to_string())
            .or_insert_with(|| QuotaGroup {
                name: raw_name.to_string(),
                models: Vec::new(),
                five_hour: None,
                weekly: None,
            });
        merge_models(entry, extract_models_from_entry(obj));
        if let Some(fh) = obj.get("five_hour").filter(|v| !v.is_null()) {
            entry.five_hour = Some(parse_quota_window(fh, FIVE_HOUR_WINDOW_SECS)?);
        }
        if let Some(wk) = obj.get("weekly").filter(|v| !v.is_null()) {
            entry.weekly = Some(parse_quota_window(wk, WEEKLY_WINDOW_SECS)?);
        }
        return Ok(());
    }

    let (group_name, mut kind) = classify_bucket_name(raw_name);
    if let Some(window_str) = obj
        .get("window")
        .or_else(|| obj.get("period"))
        .and_then(Value::as_str)
    {
        let w = window_str.to_ascii_lowercase();
        if w.contains("week") || w.contains("7d") {
            kind = WindowKind::Weekly;
        } else if w.contains("5h") || w.contains("5_hour") || w.contains("5-hour") {
            kind = WindowKind::FiveHour;
        }
    }

    let default_window_secs = match kind {
        WindowKind::FiveHour => FIVE_HOUR_WINDOW_SECS,
        WindowKind::Weekly => WEEKLY_WINDOW_SECS,
    };
    let window = parse_quota_window(item, default_window_secs)?;

    let entry = groups
        .entry(group_name.clone())
        .or_insert_with(|| QuotaGroup {
            name: group_name,
            models: Vec::new(),
            five_hour: None,
            weekly: None,
        });
    merge_models(entry, extract_models_from_entry(obj));

    match kind {
        WindowKind::FiveHour => entry.five_hour = Some(window),
        WindowKind::Weekly => entry.weekly = Some(window),
    }

    Ok(())
}

fn parse_quota_window(val: &Value, default_window_secs: u64) -> Result<QuotaWindow, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "quota window must be a JSON object".to_string())?;

    let used = if let Some(rem) = obj
        .get("remaining_fraction")
        .or_else(|| obj.get("remainingFraction"))
    {
        let frac = rem
            .as_f64()
            .ok_or_else(|| "remaining_fraction must be a number".to_string())?;
        if !frac.is_finite() {
            return Err("remaining_fraction must be finite".to_string());
        }
        remaining_fraction_to_used_bps(frac)
    } else if let Some(used_val) = obj.get("used_fraction").or_else(|| obj.get("usedFraction")) {
        let frac = used_val
            .as_f64()
            .ok_or_else(|| "used_fraction must be a number".to_string())?;
        if !frac.is_finite() {
            return Err("used_fraction must be finite".to_string());
        }
        used_fraction_to_bps(frac)
    } else if let Some(bps_val) = obj.get("used_bps") {
        let bps = bps_val
            .as_u64()
            .ok_or_else(|| "used_bps must be an integer".to_string())?;
        BasisPoints(bps.min(10_000) as u16)
    } else {
        return Err("quota bucket missing remaining_fraction".to_string());
    };

    let resets_at_secs = obj
        .get("reset_time")
        .or_else(|| obj.get("resetTime"))
        .or_else(|| obj.get("resets_at"))
        .or_else(|| obj.get("resets_at_secs"))
        .and_then(parse_timestamp_value);

    let window_secs = obj
        .get("window_secs")
        .or_else(|| obj.get("windowSecs"))
        .and_then(Value::as_u64)
        .unwrap_or(default_window_secs);

    Ok(QuotaWindow {
        used,
        resets_at_secs,
        window_secs,
    })
}

fn remaining_fraction_to_used_bps(remaining_fraction: f64) -> BasisPoints {
    let clamped = remaining_fraction.clamp(0.0, 1.0);
    used_fraction_to_bps(1.0 - clamped)
}

fn used_fraction_to_bps(used_fraction: f64) -> BasisPoints {
    let clamped = used_fraction.clamp(0.0, 1.0);
    let bps = (clamped * 10_000.0).round() as u16;
    BasisPoints(bps.min(10_000))
}

fn extract_models_from_entry(obj: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(arr) = obj.get("models").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                let m = s.trim();
                if !m.is_empty() {
                    out.push(m.to_string());
                }
            }
        }
    }
    if let Some(desc) = obj.get("description").and_then(Value::as_str) {
        out.extend(parse_models_from_description(desc));
    }
    out
}

/// Parses `"Models within this group: model-a, model-b"` descriptions.
pub fn parse_models_from_description(description: &str) -> Vec<String> {
    const PREFIX: &str = "models within this group:";
    let lower = description.to_ascii_lowercase();
    let Some(pos) = lower.find(PREFIX) else {
        return Vec::new();
    };
    let rest = &description[pos + PREFIX.len()..];
    // Stop at a blank line or newline if description has extra paragraphs.
    let list_segment = rest.lines().next().unwrap_or("");
    let mut models = Vec::new();
    for raw in list_segment.split(',') {
        let cleaned = raw.trim().trim_end_matches('.').trim();
        if !cleaned.is_empty() && !models.iter().any(|m| m == cleaned) {
            models.push(cleaned.to_string());
        }
    }
    models
}

fn merge_models(group: &mut QuotaGroup, models: Vec<String>) {
    for model in models {
        if !group.models.iter().any(|existing| existing == &model) {
            group.models.push(model);
        }
    }
}

fn most_constrained_window<'a>(
    windows: impl Iterator<Item = &'a QuotaWindow>,
) -> Option<QuotaWindow> {
    windows
        .max_by(|a, b| {
            a.used.cmp(&b.used).then_with(|| {
                // Earlier reset wins tie when usage is equal.
                b.resets_at_secs.cmp(&a.resets_at_secs)
            })
        })
        .cloned()
}

fn parse_timestamp_value(val: &Value) -> Option<u64> {
    if let Some(n) = val.as_u64() {
        // Normalize milliseconds to seconds if timestamp looks like epoch-ms.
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

/// Zero-dependency RFC 3339 timestamp parser (`YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`).
pub(crate) fn parse_rfc3339_to_unix_secs(input: &str) -> Option<u64> {
    let bytes = input.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
    {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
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

    let days = days_from_civil(year, month as i64, day as i64);
    let secs = days
        .checked_mul(86_400)?
        .checked_add((hour as i64) * 3600 + (minute as i64) * 60 + (second as i64))?
        .checked_sub(offset_secs)?;

    u64::try_from(secs).ok()
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let m_adj = month + if month > 2 { -3 } else { 9 }; // [0, 11]
    let doy = (153 * m_adj + 2) / 5 + day - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// Activity state reported by Antigravity's `--settings '{"title":{"type":"command",...}}'` callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyActivityState {
    Idle,
    Working,
    ToolRunning,
    ToolConfirmationPending,
    PendingInputs,
}

impl AgyActivityState {
    pub fn to_osc_status(self) -> OscStatus {
        match self {
            Self::Idle => OscStatus::Idle,
            Self::Working | Self::ToolRunning => OscStatus::Working,
            Self::ToolConfirmationPending | Self::PendingInputs => OscStatus::Blocked,
        }
    }
}

/// Parsed payload from Antigravity's title-command callback.
///
/// Raw email addresses are never stored; only [`Self::email_sha256`] is kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyTitleStatus {
    pub state: AgyActivityState,
    pub pending_inputs: usize,
    pub email_sha256: Option<String>,
    pub plan: Option<String>,
}

/// Computes the lowercased SHA-256 hex digest of an email address (trimmed and lowercased).
pub fn email_digest_sha256(email: &str) -> String {
    let normalized = email.trim().to_ascii_lowercase();
    let digest = Sha256::digest(normalized.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Parses the JSON status payload delivered to Antigravity's title command hook.
pub fn parse_title_callback(json: &str) -> Result<AgyTitleStatus, String> {
    let root: Value =
        serde_json::from_str(json).map_err(|e| format!("invalid agy title callback JSON: {e}"))?;
    let obj = root
        .as_object()
        .ok_or_else(|| "agy title callback payload must be a JSON object".to_string())?;

    let pending_inputs = obj
        .get("pending_inputs")
        .or_else(|| obj.get("pendingInputs"))
        .map(parse_pending_inputs_count)
        .unwrap_or(0);

    let state = if let Some(raw_state) = obj
        .get("status")
        .or_else(|| obj.get("state"))
        .and_then(Value::as_str)
    {
        parse_activity_state(raw_state)?
    } else if obj
        .get("tool_confirmation_pending")
        .or_else(|| obj.get("toolConfirmationPending"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        AgyActivityState::ToolConfirmationPending
    } else if pending_inputs > 0 {
        AgyActivityState::PendingInputs
    } else if obj
        .get("tool_running")
        .or_else(|| obj.get("toolRunning"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        AgyActivityState::ToolRunning
    } else if obj.get("working").and_then(Value::as_bool).unwrap_or(false) {
        AgyActivityState::Working
    } else if obj.get("idle").and_then(Value::as_bool).unwrap_or(false) {
        AgyActivityState::Idle
    } else {
        return Err("agy title callback missing recognizable activity state".to_string());
    };

    let account_obj = obj.get("account").and_then(Value::as_object);

    let email_sha256 = obj
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| {
            account_obj
                .and_then(|a| a.get("email"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(email_digest_sha256);

    let plan = obj
        .get("plan")
        .and_then(Value::as_str)
        .or_else(|| {
            account_obj
                .and_then(|a| a.get("plan"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    Ok(AgyTitleStatus {
        state,
        pending_inputs,
        email_sha256,
        plan,
    })
}

fn parse_pending_inputs_count(val: &Value) -> usize {
    if let Some(n) = val.as_u64() {
        return n as usize;
    }
    if let Some(arr) = val.as_array() {
        return arr.len();
    }
    if let Some(b) = val.as_bool() {
        return usize::from(b);
    }
    0
}

fn parse_activity_state(raw: &str) -> Result<AgyActivityState, String> {
    let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
    match normalized.as_str() {
        "idle" => Ok(AgyActivityState::Idle),
        "working" => Ok(AgyActivityState::Working),
        "tool_running" | "toolrunning" => Ok(AgyActivityState::ToolRunning),
        "tool_confirmation_pending" | "toolconfirmationpending" => {
            Ok(AgyActivityState::ToolConfirmationPending)
        }
        "pending_inputs" | "pendinginputs" => Ok(AgyActivityState::PendingInputs),
        other => Err(format!("unknown agy activity state: {other}")),
    }
}

/// Classification of the latest terminal error in Antigravity's `transcript.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgyErrorCause {
    Quota,
    Transient,
}

/// Inspects the latest non-`CHECKPOINT` record in `transcript.jsonl` for
/// `type == "ERROR_MESSAGE"`, `source == "SYSTEM"`, `status == "DONE"` and
/// classifies quota vs transient failures.
pub fn classify_transcript_tail(jsonl: &str) -> Option<AgyErrorCause> {
    for raw_line in jsonl.lines().rev() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            // A malformed/truncated tail line is not a completed system error.
            return None;
        };
        let record_type = record.get("type").and_then(Value::as_str).unwrap_or("");
        if record_type == "CHECKPOINT" {
            continue;
        }

        let source = record.get("source").and_then(Value::as_str).unwrap_or("");
        let status = record.get("status").and_then(Value::as_str).unwrap_or("");
        if record_type != "ERROR_MESSAGE" || source != "SYSTEM" || status != "DONE" {
            return None;
        }

        let mut text_buf = String::new();
        collect_strings(&record, &mut text_buf);
        let lower = text_buf.to_ascii_lowercase();

        if QUOTA_ERROR_PATTERNS.iter().any(|pat| lower.contains(pat)) {
            return Some(AgyErrorCause::Quota);
        }
        if TRANSIENT_ERROR_PATTERNS
            .iter()
            .any(|pat| lower.contains(pat))
        {
            return Some(AgyErrorCause::Transient);
        }
        return None;
    }

    None
}

fn collect_strings(val: &Value, out: &mut String) {
    match val {
        Value::String(s) => {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(s);
        }
        Value::Array(arr) => {
            for item in arr {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for item in map.values() {
                collect_strings(item, out);
            }
        }
        _ => {}
    }
}

/// Extracts only public user/assistant turns (`user_message_chunk` and
/// `agent_message_chunk`) from ACP messages, excluding thoughts and tool calls.
pub fn extract_acp_public_turns(acp_messages: &[Value]) -> Vec<PublicTurn> {
    let mut turns: Vec<PublicTurn> = Vec::new();

    for msg in acp_messages {
        let update = msg
            .get("params")
            .and_then(|p| p.get("update"))
            .unwrap_or(msg);

        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("session_update"))
            .or_else(|| update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let role = match kind {
            "user_message_chunk" => "user",
            "agent_message_chunk" => "assistant",
            _ => continue,
        };

        let text = extract_acp_chunk_text(update);
        if text.is_empty() {
            continue;
        }

        if let Some(last) = turns.last_mut()
            && last.role == role
        {
            last.text.push_str(&text);
        } else {
            turns.push(PublicTurn {
                role: role.to_string(),
                text,
            });
        }
    }

    turns
}

fn extract_acp_chunk_text(update: &Value) -> String {
    if let Some(content) = update.get("content") {
        return extract_text_from_content(content);
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn extract_text_from_content(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Object(map) => {
            if let Some(block_type) = map.get("type").and_then(Value::as_str)
                && block_type != "text"
            {
                return String::new();
            }
            map.get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        }
        Value::Array(items) => {
            let mut joined = String::new();
            for item in items {
                joined.push_str(&extract_text_from_content(item));
            }
            joined
        }
        _ => String::new(),
    }
}

/// Returns `true` if `value` references a private Antigravity transcript path.
pub fn contains_private_transcript_path(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    PRIVATE_TRANSCRIPT_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Redacts lines referencing private Antigravity transcript paths from a screen tail.
pub fn sanitize_public_screen_tail(screen_tail: &str) -> String {
    let mut lines = Vec::new();
    for line in screen_tail.lines() {
        if contains_private_transcript_path(line) {
            lines.push("[redacted private transcript path]".to_string());
        } else {
            lines.push(line.to_string());
        }
    }
    lines.join("\n")
}

/// First-class Vapor [`ProviderAdapter`] for Antigravity (`agy`).
#[derive(Debug, Clone, Default)]
pub struct AntigravityAdapter {
    /// Optional binary path override (defaults to `VAPOR_AGY_BIN` -> `OH_AGY_BIN` -> `"agy"`).
    pub bin_override: Option<String>,
    /// Optional title-callback command wired via `--settings '{"title":{"type":"command","command":"..."}}'`.
    pub title_command: Option<String>,
}

impl AntigravityAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_bin(bin: impl Into<String>) -> Self {
        Self {
            bin_override: Some(bin.into()),
            title_command: None,
        }
    }

    pub fn with_title_command(mut self, command: impl Into<String>) -> Self {
        self.title_command = Some(command.into());
        self
    }

    fn resolve_bin(&self) -> String {
        resolve_agy_bin_with(self.bin_override.as_deref(), |key| std::env::var(key).ok())
    }

    /// Builds a public-only [`HandoffBundle`] including extracted ACP public turns,
    /// writes the private handoff JSON to `handoff_dir`, and returns the bundle.
    #[allow(clippy::too_many_arguments)]
    pub fn build_handoff_with_turns(
        &self,
        session_id: &SessionId,
        cwd: &str,
        source_account: &AccountRecord,
        target_account: &AccountRecord,
        screen_tail: &str,
        recent_turns: Vec<PublicTurn>,
        handoff_dir: &Path,
    ) -> Result<HandoffBundle, String> {
        let dir_str = handoff_dir.to_string_lossy();
        if contains_private_transcript_path(&dir_str) {
            return Err(format!(
                "refusing to write handoff into private transcript directory: {dir_str}"
            ));
        }
        if recent_turns
            .iter()
            .any(|t| contains_private_transcript_path(&t.text))
        {
            return Err(
                "refusing to include private transcript path in public handoff turns".into(),
            );
        }

        let redacted_screen_tail = sanitize_public_screen_tail(screen_tail);
        let handoff_id = compute_handoff_id(
            &session_id.0,
            &source_account.id.0,
            &target_account.id.0,
            cwd,
            &redacted_screen_tail,
        );

        fs::create_dir_all(handoff_dir).map_err(|e| {
            format!(
                "failed to create handoff dir {}: {e}",
                handoff_dir.display()
            )
        })?;
        let handoff_path = handoff_dir.join(format!("{handoff_id}.json"));

        let continuation_prompt = build_continuation_prompt(
            &handoff_id,
            &handoff_path,
            cwd,
            source_account.provider,
            target_account.provider,
            &redacted_screen_tail,
        );

        let bundle = HandoffBundle {
            handoff_id,
            session_id: session_id.clone(),
            cwd: cwd.to_string(),
            source_provider: source_account.provider,
            source_account: source_account.id.clone(),
            target_provider: target_account.provider,
            target_account: target_account.id.clone(),
            active_prompt: None,
            recent_turns,
            redacted_screen_tail,
            staged_transcript_path: None,
            watermark: None,
            continuation_prompt,
        };

        let payload = serde_json::to_string_pretty(&bundle)
            .map_err(|e| format!("failed to serialize handoff bundle: {e}"))?;
        write_private_file(&handoff_path, payload.as_bytes())?;

        Ok(bundle)
    }
}

fn resolve_agy_bin_with<F>(override_bin: Option<&str>, lookup_env: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(bin) = override_bin.map(str::trim).filter(|s| !s.is_empty()) {
        return bin.to_string();
    }
    for key in ["VAPOR_AGY_BIN", "OH_AGY_BIN"] {
        if let Some(val) = lookup_env(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    "agy".to_string()
}

fn compute_handoff_id(
    session_id: &str,
    source_account: &str,
    target_account: &str,
    cwd: &str,
    redacted_tail: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(session_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(source_account.as_bytes());
    hasher.update(b"\0");
    hasher.update(target_account.as_bytes());
    hasher.update(b"\0");
    hasher.update(cwd.as_bytes());
    hasher.update(b"\0");
    hasher.update(redacted_tail.as_bytes());
    let digest = hasher.finalize();
    let mut suffix = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut suffix, "{byte:02x}");
    }
    format!("agy-handoff-{suffix}")
}

fn build_continuation_prompt(
    handoff_id: &str,
    handoff_path: &Path,
    cwd: &str,
    source_provider: ProviderKind,
    target_provider: ProviderKind,
    redacted_tail: &str,
) -> String {
    let tail_excerpt = truncate_tail(redacted_tail, MAX_CONTINUATION_TAIL_CHARS);
    let mut prompt = format!(
        "Continue this Vapor session in `{cwd}` (handoff `{handoff_id}`, {} -> {}).\n\
         Public handoff bundle: `{}`.\n\
         Inspect the workspace and continue from the current state.",
        source_provider.as_str(),
        target_provider.as_str(),
        handoff_path.display()
    );
    if !tail_excerpt.trim().is_empty() {
        prompt.push_str("\n\nRecent redacted screen output:\n");
        prompt.push_str(tail_excerpt);
    }
    prompt
}

fn truncate_tail(s: &str, max_chars: usize) -> &str {
    let char_count = s.chars().count();
    if char_count <= max_chars {
        return s;
    }
    let skip = char_count - max_chars;
    match s.char_indices().nth(skip) {
        Some((byte_idx, _)) => &s[byte_idx..],
        None => s,
    }
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::write(path, bytes)
        .map_err(|e| format!("failed to write handoff {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(path, perms)
            .map_err(|e| format!("failed to chmod handoff {}: {e}", path.display()))?;
    }
    Ok(())
}

impl ProviderAdapter for AntigravityAdapter {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Antigravity
    }

    fn supports_images(&self) -> bool {
        false
    }

    fn build_spawn_spec(
        &self,
        account: &AccountRecord,
        cwd: &str,
        model: Option<&str>,
        extra_args: &[String],
    ) -> Result<SpawnSpec, String> {
        if account.provider != ProviderKind::Antigravity {
            return Err(format!(
                "AntigravityAdapter cannot spawn provider `{}`",
                account.provider.as_str()
            ));
        }

        let mut argv = Vec::new();
        if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
            argv.push("--model".to_string());
            argv.push(m.to_string());
        }
        if let Some(cmd) = self
            .title_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let settings = serde_json::json!({
                "title": {
                    "type": "command",
                    "command": cmd,
                }
            });
            argv.push("--settings".to_string());
            argv.push(settings.to_string());
        }
        argv.extend(extra_args.iter().cloned());

        let env = vec![
            (
                "AGY_CLI_DISABLE_AUTO_UPDATE".to_string(),
                "true".to_string(),
            ),
            ("AGY_CLI_HIDE_ACCOUNT_INFO".to_string(), "true".to_string()),
        ];

        Ok(SpawnSpec {
            program: self.resolve_bin(),
            argv,
            env,
            cwd: cwd.to_string(),
            initial_prompt_via_queue: true,
        })
    }

    fn build_handoff(
        &self,
        session_id: &SessionId,
        cwd: &str,
        source_account: &AccountRecord,
        target_account: &AccountRecord,
        screen_tail: &str,
        handoff_dir: &Path,
    ) -> Result<HandoffBundle, String> {
        self.build_handoff_with_turns(
            session_id,
            cwd,
            source_account,
            target_account,
            screen_tail,
            Vec::new(),
            handoff_dir,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use vapor_proto::{AccountId, AccountReadiness};

    fn sample_account(id: &str, provider: ProviderKind) -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: id.to_string(),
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

    #[test]
    fn parses_agy_models_and_caps_at_256() {
        let raw = "gemini-2.5-pro\tGemini 2.5 Pro\n\
                   \n\
                   not-a-tab-line\n\
                   claude-sonnet-4\tClaude Sonnet 4\n\
                   gemini-2.5-pro\tDuplicate Should Skip\n\
                   bare-id-only\t\n";
        let models = parse_agy_models(raw);
        assert_eq!(
            models,
            vec![
                AntigravityModel {
                    id: "gemini-2.5-pro".into(),
                    label: "Gemini 2.5 Pro".into(),
                },
                AntigravityModel {
                    id: "claude-sonnet-4".into(),
                    label: "Claude Sonnet 4".into(),
                },
                AntigravityModel {
                    id: "bare-id-only".into(),
                    label: "bare-id-only".into(),
                },
            ]
        );

        let mut big = String::new();
        for i in 0..300 {
            big.push_str(&format!("model-{i}\tModel {i}\n"));
        }
        let capped = parse_agy_models(&big);
        assert_eq!(capped.len(), MAX_ANTIGRAVITY_MODELS);
        assert_eq!(capped[0].id, "model-0");
        assert_eq!(capped[255].id, "model-255");
    }

    #[test]
    fn parses_agy_usage_json_buckets_and_descriptions() {
        let json = r#"{
            "buckets": [
                {
                    "id": "gemini-5h",
                    "remaining_fraction": 0.75,
                    "reset_time": "2026-12-04T20:00:00Z",
                    "description": "Models within this group: gemini-2.5-pro, gemini-2.5-flash."
                },
                {
                    "id": "gemini-weekly",
                    "remaining_fraction": 0.60,
                    "reset_time": 1796600000,
                    "description": "Models within this group: gemini-2.5-pro, gemini-2.5-flash"
                },
                {
                    "id": "3p-5h",
                    "remaining_fraction": 0.10,
                    "reset_time": "2026-12-04T19:30:00Z",
                    "description": "Models within this group: claude-opus-4, claude-sonnet-4"
                },
                {
                    "id": "3p-weekly",
                    "remaining_fraction": 0.25,
                    "reset_time": "2026-12-10T00:00:00Z",
                    "description": "Models within this group: claude-opus-4, claude-sonnet-4"
                }
            ]
        }"#;

        let snap = parse_agy_usage_json(json, 1_796_400_000).expect("valid usage json");
        assert_eq!(snap.observed_at_secs, 1_796_400_000);
        assert_eq!(snap.groups.len(), 2);

        let third_party = snap.groups.iter().find(|g| g.name == "3p").unwrap();
        assert_eq!(third_party.models, vec!["claude-opus-4", "claude-sonnet-4"]);
        assert_eq!(
            third_party.five_hour.as_ref().unwrap().used,
            BasisPoints(9_000)
        );
        assert_eq!(
            third_party.five_hour.as_ref().unwrap().window_secs,
            FIVE_HOUR_WINDOW_SECS
        );
        assert_eq!(
            third_party.weekly.as_ref().unwrap().used,
            BasisPoints(7_500)
        );
        assert_eq!(
            third_party.weekly.as_ref().unwrap().window_secs,
            WEEKLY_WINDOW_SECS
        );

        let gemini = snap.groups.iter().find(|g| g.name == "gemini").unwrap();
        assert_eq!(gemini.models, vec!["gemini-2.5-pro", "gemini-2.5-flash"]);
        assert_eq!(gemini.five_hour.as_ref().unwrap().used, BasisPoints(2_500));
        assert_eq!(
            gemini.weekly.as_ref().unwrap().resets_at_secs,
            Some(1_796_600_000)
        );

        // Top-level windows reflect the most constrained group.
        assert_eq!(snap.five_hour.as_ref().unwrap().used, BasisPoints(9_000));
        assert_eq!(snap.weekly.as_ref().unwrap().used, BasisPoints(7_500));
    }

    #[test]
    fn parses_agy_usage_json_real_command_data_envelope() {
        let json = r#"{
            "conversation_id": "",
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "earned_reset_available": true,
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "models": ["Gemini 2.5 Pro", "Gemini 2.5 Flash"],
                            "buckets": [
                                {
                                    "id": "gemini-5h",
                                    "window": "5h",
                                    "remaining_fraction": 0.85,
                                    "reset_time": "2026-12-05T03:00:00Z"
                                },
                                {
                                    "id": "gemini-weekly",
                                    "window": "weekly",
                                    "remaining_fraction": 0.696,
                                    "reset_time": "2026-12-10T03:58:24Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "models": ["Claude Sonnet 4", "Claude Opus 4", "GPT-OSS"],
                            "buckets": [
                                {
                                    "id": "3p-5h",
                                    "window": "5h",
                                    "remaining_fraction": 0.40,
                                    "reset_time": "2026-12-05T01:30:00Z"
                                },
                                {
                                    "id": "3p-weekly",
                                    "window": "weekly",
                                    "remaining_fraction": 0.50,
                                    "reset_time": "2026-12-10T03:58:24Z"
                                }
                            ]
                        }
                    ]
                }
            }
        }"#;

        let snap = parse_agy_usage_json(json, 1_796_400_000).expect("valid command.data envelope");
        assert_eq!(snap.observed_at_secs, 1_796_400_000);
        assert!(snap.earned_reset_available);
        assert_eq!(snap.groups.len(), 2);

        let gemini = snap
            .groups
            .iter()
            .find(|g| g.name == "gemini")
            .expect("gemini group");
        assert_eq!(gemini.models, vec!["Gemini 2.5 Pro", "Gemini 2.5 Flash"]);
        assert_eq!(gemini.five_hour.as_ref().unwrap().used, BasisPoints(1_500));
        assert!(gemini.five_hour.as_ref().unwrap().resets_at_secs.is_some());
        assert_eq!(gemini.weekly.as_ref().unwrap().used, BasisPoints(3_040));
        assert_eq!(
            gemini.weekly.as_ref().unwrap().window_secs,
            WEEKLY_WINDOW_SECS
        );
        assert!(gemini.weekly.as_ref().unwrap().resets_at_secs.is_some());

        let claude_gpt = snap
            .groups
            .iter()
            .find(|g| g.name == "3p")
            .expect("3p group");
        assert_eq!(
            claude_gpt.models,
            vec!["Claude Sonnet 4", "Claude Opus 4", "GPT-OSS"]
        );
        assert_eq!(
            claude_gpt.five_hour.as_ref().unwrap().used,
            BasisPoints(6_000)
        );
        assert_eq!(claude_gpt.weekly.as_ref().unwrap().used, BasisPoints(5_000));

        // Most constrained group wins top-level five_hour and weekly windows.
        assert_eq!(snap.five_hour.as_ref().unwrap().used, BasisPoints(6_000));
        assert_eq!(snap.weekly.as_ref().unwrap().used, BasisPoints(5_000));

        // Direct `data` wrapper with nested buckets is also supported.
        let direct_data = r#"{
            "data": {
                "groups": [
                    {
                        "name": "Gemini Models",
                        "buckets": [
                            {
                                "id": "gemini-5h",
                                "window": "5h",
                                "remaining_fraction": 0.50,
                                "reset_time": 1796500000
                            }
                        ]
                    }
                ]
            }
        }"#;
        let direct_snap =
            parse_agy_usage_json(direct_data, 1_796_400_000).expect("valid direct data envelope");
        assert_eq!(direct_snap.groups.len(), 1);
        assert_eq!(
            direct_snap.five_hour.as_ref().unwrap().used,
            BasisPoints(5_000)
        );
    }

    #[test]
    fn parses_title_callback_and_hashes_email() {
        let payload = r#"{
            "status": "tool_confirmation_pending",
            "pending_inputs": 2,
            "email": "  Alice@Example.COM ",
            "plan": "ultra"
        }"#;
        let parsed = parse_title_callback(payload).expect("valid title callback");
        assert_eq!(parsed.state, AgyActivityState::ToolConfirmationPending);
        assert_eq!(parsed.state.to_osc_status(), OscStatus::Blocked);
        assert_eq!(parsed.pending_inputs, 2);
        assert_eq!(parsed.plan.as_deref(), Some("ultra"));
        assert_eq!(
            parsed.email_sha256.as_deref(),
            Some(email_digest_sha256("alice@example.com").as_str())
        );

        // Verify SHA-256 digest is lowercase 64-char hex and never leaks raw email.
        let digest = email_digest_sha256("Alice@Example.com");
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        let serialized = serde_json::to_string(&parsed).unwrap();
        assert!(
            !serialized
                .to_ascii_lowercase()
                .contains("alice@example.com")
        );

        for (raw, expected) in [
            ("idle", AgyActivityState::Idle),
            ("working", AgyActivityState::Working),
            ("tool_running", AgyActivityState::ToolRunning),
            ("pending_inputs", AgyActivityState::PendingInputs),
        ] {
            let p = format!(r#"{{"status":"{raw}"}}"#);
            assert_eq!(parse_title_callback(&p).unwrap().state, expected);
        }
    }

    #[test]
    fn classifies_transcript_tail_quota_vs_transient_ignoring_checkpoints() {
        let quota_tail = concat!(
            r#"{"type":"USER_MESSAGE","source":"USER","status":"DONE","text":"hi"}"#,
            "\n",
            r#"{"type":"ERROR_MESSAGE","source":"SYSTEM","status":"DONE","error":"RESOURCE_EXHAUSTED (code 429): You have exhausted your quota"}"#,
            "\n",
            r#"{"type":"CHECKPOINT","source":"SYSTEM","status":"DONE"}"#,
            "\n"
        );
        assert_eq!(
            classify_transcript_tail(quota_tail),
            Some(AgyErrorCause::Quota)
        );

        let transient_tail = concat!(
            r#"{"type":"ERROR_MESSAGE","source":"SYSTEM","status":"DONE","message":"UNAVAILABLE (code 503): upstream failed"}"#,
            "\n",
            r#"{"type":"CHECKPOINT","source":"SYSTEM","status":"DONE"}"#,
            "\n"
        );
        assert_eq!(
            classify_transcript_tail(transient_tail),
            Some(AgyErrorCause::Transient)
        );

        // Earlier error followed by a normal agent message must NOT trigger.
        let recovered = concat!(
            r#"{"type":"ERROR_MESSAGE","source":"SYSTEM","status":"DONE","error":"quota exceeded"}"#,
            "\n",
            r#"{"type":"AGENT_MESSAGE","source":"AGENT","status":"DONE","text":"recovered"}"#,
            "\n",
            r#"{"type":"CHECKPOINT","source":"SYSTEM","status":"DONE"}"#,
            "\n"
        );
        assert_eq!(classify_transcript_tail(recovered), None);

        // Non-DONE or non-SYSTEM errors must NOT trigger.
        let wrong_source =
            r#"{"type":"ERROR_MESSAGE","source":"AGENT","status":"DONE","error":"quota exceeded"}"#;
        assert_eq!(classify_transcript_tail(wrong_source), None);

        let wrong_status = r#"{"type":"ERROR_MESSAGE","source":"SYSTEM","status":"RUNNING","error":"quota exceeded"}"#;
        assert_eq!(classify_transcript_tail(wrong_status), None);

        // Every documented transient pattern matches.
        for pat in TRANSIENT_ERROR_PATTERNS {
            let line = json!({
                "type": "ERROR_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "error": pat,
            })
            .to_string();
            assert_eq!(
                classify_transcript_tail(&line),
                Some(AgyErrorCause::Transient),
                "expected transient for pattern `{pat}`"
            );
        }

        // Every documented quota pattern matches.
        for pat in QUOTA_ERROR_PATTERNS {
            let line = json!({
                "type": "ERROR_MESSAGE",
                "source": "SYSTEM",
                "status": "DONE",
                "error": pat,
            })
            .to_string();
            assert_eq!(
                classify_transcript_tail(&line),
                Some(AgyErrorCause::Quota),
                "expected quota for pattern `{pat}`"
            );
        }
    }

    #[test]
    fn extracts_only_acp_public_turns() {
        let messages = vec![
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "user_message_chunk",
                        "content": { "type": "text", "text": "Fix the " }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "user_message_chunk",
                        "content": { "type": "text", "text": "parser." }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": { "type": "text", "text": "secret internal reasoning" }
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-1",
                        "title": "read_file"
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Done!" }
                    }
                }
            }),
        ];

        let turns = extract_acp_public_turns(&messages);
        assert_eq!(
            turns,
            vec![
                PublicTurn {
                    role: "user".into(),
                    text: "Fix the parser.".into(),
                },
                PublicTurn {
                    role: "assistant".into(),
                    text: "Done!".into(),
                },
            ]
        );
    }

    #[test]
    fn adapter_spawn_spec_and_bin_resolution() {
        assert_eq!(
            resolve_agy_bin_with(None, |k| {
                if k == "VAPOR_AGY_BIN" {
                    Some("/opt/bin/vapor-agy".into())
                } else if k == "OH_AGY_BIN" {
                    Some("/opt/bin/oh-agy".into())
                } else {
                    None
                }
            }),
            "/opt/bin/vapor-agy"
        );
        assert_eq!(
            resolve_agy_bin_with(None, |k| {
                if k == "OH_AGY_BIN" {
                    Some("/opt/bin/oh-agy".into())
                } else {
                    None
                }
            }),
            "/opt/bin/oh-agy"
        );
        assert_eq!(resolve_agy_bin_with(None, |_| None), "agy");

        let adapter = AntigravityAdapter::with_bin("/usr/local/bin/agy")
            .with_title_command("/usr/local/bin/vapor-title-hook");
        assert_eq!(adapter.kind(), ProviderKind::Antigravity);
        assert!(!adapter.supports_images());

        let acc = sample_account("agy-1", ProviderKind::Antigravity);
        let spec = adapter
            .build_spawn_spec(
                &acc,
                "/tmp/work",
                Some("gemini-2.5-pro"),
                &["--yolo".to_string()],
            )
            .expect("spawn spec");

        assert_eq!(spec.program, "/usr/local/bin/agy");
        assert_eq!(spec.cwd, "/tmp/work");
        assert!(spec.initial_prompt_via_queue);
        assert_eq!(&spec.argv[0..2], &["--model", "gemini-2.5-pro"]);
        assert_eq!(spec.argv[2], "--settings");
        let settings_val: Value = serde_json::from_str(&spec.argv[3]).unwrap();
        assert_eq!(settings_val["title"]["type"], "command");
        assert_eq!(
            settings_val["title"]["command"],
            "/usr/local/bin/vapor-title-hook"
        );
        assert_eq!(spec.argv[4], "--yolo");
        assert!(
            spec.env
                .contains(&("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into()))
        );
        assert!(
            spec.env
                .contains(&("AGY_CLI_HIDE_ACCOUNT_INFO".into(), "true".into()))
        );

        // Wrong provider account is rejected.
        let claude_acc = sample_account("claude-1", ProviderKind::Claude);
        assert!(
            adapter
                .build_spawn_spec(&claude_acc, "/tmp/work", None, &[])
                .is_err()
        );
    }

    #[test]
    fn adapter_handoff_writes_private_json_and_blocks_transcript_leaks() {
        let adapter = AntigravityAdapter::new();
        let src = sample_account("agy-a", ProviderKind::Antigravity);
        let dst = sample_account("agy-b", ProviderKind::Antigravity);
        let sid = SessionId("sess-42".into());

        let tmp_dir =
            std::env::temp_dir().join(format!("vapor-agy-handoff-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);

        let dirty_tail = "Running cargo test...\n\
                          Log: /Users/bg/.gemini/antigravity-cli/brain/abc/.system_generated/logs/transcript.jsonl\n\
                          3 tests passed";

        let bundle = adapter
            .build_handoff(&sid, "/tmp/repo", &src, &dst, dirty_tail, &tmp_dir)
            .expect("handoff should succeed");

        assert_eq!(bundle.staged_transcript_path, None);
        assert!(!contains_private_transcript_path(
            &bundle.redacted_screen_tail
        ));
        assert!(!contains_private_transcript_path(
            &bundle.continuation_prompt
        ));
        assert!(
            bundle
                .redacted_screen_tail
                .contains("[redacted private transcript path]")
        );
        assert!(bundle.redacted_screen_tail.contains("3 tests passed"));

        let written_path = tmp_dir.join(format!("{}.json", bundle.handoff_id));
        assert!(written_path.exists());
        let roundtrip: HandoffBundle =
            serde_json::from_str(&fs::read_to_string(&written_path).unwrap()).unwrap();
        assert_eq!(roundtrip, bundle);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&written_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Refuses writing handoff into a private transcript directory.
        let bad_dir = Path::new("/tmp/.gemini/antigravity-cli/brain/leak");
        assert!(
            adapter
                .build_handoff(&sid, "/tmp/repo", &src, &dst, "clean", bad_dir)
                .is_err()
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
