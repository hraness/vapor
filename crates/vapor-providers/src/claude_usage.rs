//! Native zero-turn Claude Code `/usage` prober.
//!
//! Runs `claude` with strict zero-turn, zero-cost, tool-less, hook-less flags
//! (`--max-turns 0 -p /usage`) under `TZ=UTC`, verifies safety invariants on the
//! JSON payload, parses 5-hour and 7-day quota windows using pure-integer
//! Gregorian UTC date math (zero `chrono` dependency), and passively inspects
//! `<config_dir>/.claude.json` for the 5-hour limit reset offer flag.

use crate::antigravity::{FIVE_HOUR_WINDOW_SECS, WEEKLY_WINDOW_SECS};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vapor_proto::{BasisPoints, QuotaWindow, UsageSnapshot};

/// Isolation and safety flags for the zero-turn Claude `/usage` probe.
pub const CLAUDE_USAGE_FLAGS: [&str; 15] = [
    "--setting-sources",
    "",
    "--safe-mode",
    "--restricted",
    "--tools",
    "",
    "--disallowedTools",
    "mcp__*",
    "--strict-mcp-config",
    "--mcp-config",
    r#"{"mcpServers":{}}"#,
    "--settings",
    r#"{"disableAllHooks":true}"#,
    "--prompt-suggestions",
    "false",
];

/// Zero-turn JSON invocation arguments for the Claude `/usage` probe.
pub const CLAUDE_USAGE_ARGS: [&str; 7] = [
    "--no-session-persistence",
    "--output-format",
    "json",
    "--max-turns",
    "0",
    "-p",
    "/usage",
];

/// Maximum size of `<config_dir>/.claude.json` read by [`limit_reset_offered`] (2 MiB).
const MAX_CLAUDE_JSON_BYTES: usize = 2 * 1024 * 1024;

/// Maximum stdout/stderr bytes captured per stream from the `claude` subprocess (2 MiB).
const MAX_SUBPROCESS_STREAM_BYTES: usize = 2 * 1024 * 1024;

/// Tolerance added to a quota window span when validating parsed reset timestamps (1 hour).
const RESET_WINDOW_SLACK_SECS: u64 = 3_600;

/// Minimum weekly utilization (98.00%) required for `earned_reset_available`.
const EARNED_RESET_MIN_USED_BPS: u16 = 9_800;

/// Minimum remaining time (> 24 hours) required for `earned_reset_available`.
const EARNED_RESET_MIN_REMAINING_SECS: u64 = 86_400;

/// Upper bound on `observed_at_secs` accepted by calendar arithmetic (~year 100,000 CE)
/// so integer date conversions can never overflow even on arbitrary fuzzed inputs.
const MAX_SUPPORTED_EPOCH_SECS: u64 = 3_000_000_000_000;

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Parsed result of a zero-turn Claude Code `/usage` probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeUsageReport {
    pub snapshot: UsageSnapshot,
    pub fable_weekly: Option<QuotaWindow>,
    pub five_hour_limit_reset_offered: bool,
}

/// Parses Claude CLI's `--output-format json` payload from a zero-turn `/usage`
/// invocation into a [`ClaudeUsageReport`].
///
/// Handles both a single JSON object and a JSON array of event objects.
/// Enforces zero-turn / zero-cost safety invariants before accepting any output.
pub fn parse_claude_usage_json(
    raw: &str,
    observed_at_secs: u64,
) -> Result<ClaudeUsageReport, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty Claude /usage JSON output".to_string());
    }

    let root: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid Claude /usage JSON: {e}"))?;

    let mut objects: Vec<&serde_json::Map<String, Value>> = Vec::new();
    match &root {
        Value::Object(map) => objects.push(map),
        Value::Array(items) => {
            for item in items {
                if let Some(map) = item.as_object() {
                    objects.push(map);
                }
            }
            if objects.is_empty() {
                return Err("Claude /usage JSON array contained no event objects".to_string());
            }
        }
        _ => {
            return Err(
                "Claude /usage JSON root must be an object or array of event objects".to_string(),
            );
        }
    }

    for obj in &objects {
        verify_zero_cost_invariants(obj)?;
    }

    let candidates = collect_usage_text_candidates(&objects);
    if candidates.is_empty() {
        return Err("no /usage text body found in Claude JSON output".to_string());
    }

    let mut parsed_windows: Option<ParsedUsageWindows> = None;
    for candidate in &candidates {
        let cleaned = clean_usage_text(candidate);
        let parsed = parse_usage_text(&cleaned, observed_at_secs);
        if parsed.five_hour.is_some() || parsed.weekly.is_some() || parsed.fable_weekly.is_some() {
            parsed_windows = Some(parsed);
            break;
        }
    }

    let Some(windows) = parsed_windows else {
        return Err("no Claude usage windows found in /usage text body".to_string());
    };

    // `/usage` alone cannot confirm whether Anthropic is offering a free weekly reset
    // on `claude.ai/settings/usage`. Never guess `earned_reset_available = true`;
    // `vapord` verifies reset eligibility via `vapor-browser` only when
    // `is_weekly_reset_candidate` is true.
    Ok(ClaudeUsageReport {
        snapshot: UsageSnapshot {
            observed_at_secs,
            five_hour: windows.five_hour,
            weekly: windows.weekly,
            groups: Vec::new(),
            earned_reset_available: false,
        },
        fable_weekly: windows.fable_weekly,
        five_hour_limit_reset_offered: false,
    })
}

/// Returns `true` when a Claude usage snapshot is weekly-exhausted (>= 98% used
/// with > 24 hours remaining), meaning it is a candidate for verifying a free
/// reset offer on `https://claude.ai/settings/usage`.
pub fn is_weekly_reset_candidate(snapshot: &UsageSnapshot, observed_at_secs: u64) -> bool {
    snapshot.weekly.as_ref().is_some_and(|weekly| {
        weekly.used.0 >= EARNED_RESET_MIN_USED_BPS
            && weekly.resets_at_secs.is_some_and(|ts| {
                ts.saturating_sub(observed_at_secs) > EARNED_RESET_MIN_REMAINING_SECS
            })
    })
}

/// Passively reads `<config_dir>/.claude.json` (bounded to <= 2 MiB) and returns
/// `true` iff `cachedGrowthBookFeatures.tengu_cedar_ember.enabled == true`.
pub fn limit_reset_offered(config_dir: &Path) -> bool {
    let path = config_dir.join(".claude.json");
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    if meta.len() > MAX_CLAUDE_JSON_BYTES as u64 {
        return false;
    }

    let Ok(file) = File::open(&path) else {
        return false;
    };
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_CLAUDE_JSON_BYTES));
    if file
        .take((MAX_CLAUDE_JSON_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    if buf.len() > MAX_CLAUDE_JSON_BYTES {
        return false;
    }

    let Ok(val) = serde_json::from_slice::<Value>(&buf) else {
        return false;
    };

    val.get("cachedGrowthBookFeatures")
        .and_then(|v| v.get("tengu_cedar_ember"))
        .and_then(|v| v.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Runs `claude_bin` synchronously in a private `0700` temporary working directory
/// with [`CLAUDE_USAGE_FLAGS`], [`CLAUDE_USAGE_ARGS`], `TZ=UTC`, and optional
/// `CLAUDE_CONFIG_DIR`, enforcing `timeout` cleanly and cleaning up on exit.
pub fn probe_claude_usage_sync(
    claude_bin: &str,
    config_dir: Option<&Path>,
    observed_at_secs: u64,
    timeout: Duration,
) -> Result<ClaudeUsageReport, String> {
    let temp_dir = PrivateTempDir::create()?;

    let mut cmd = Command::new(claude_bin);
    cmd.current_dir(temp_dir.path())
        .args(CLAUDE_USAGE_FLAGS)
        .args(CLAUDE_USAGE_ARGS)
        .env("TZ", "UTC")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{claude_bin}`: {e}"))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| "failed to capture child stdout".to_string())?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| "failed to capture child stderr".to_string())?;

    let stdout_handle =
        thread::spawn(move || read_bounded(stdout_pipe, MAX_SUBPROCESS_STREAM_BYTES));
    let stderr_handle =
        thread::spawn(move || read_bounded(stderr_pipe, MAX_SUBPROCESS_STREAM_BYTES));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(format!(
                        "claude /usage probe timed out after {}ms",
                        timeout.as_millis()
                    ));
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Err(format!("failed while waiting for `{claude_bin}`: {e}"));
            }
        }
    };

    let stdout_bytes = stdout_handle
        .join()
        .map_err(|_| "stdout reader thread panicked".to_string())??;
    let stderr_bytes = stderr_handle
        .join()
        .map_err(|_| "stderr reader thread panicked".to_string())??;

    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let snippet = stderr_text.trim();
        return Err(if snippet.is_empty() {
            format!("claude /usage probe failed with status {status}")
        } else {
            format!("claude /usage probe failed with status {status}: {snippet}")
        });
    }

    let stdout_str = String::from_utf8(stdout_bytes)
        .map_err(|e| format!("claude /usage stdout was not valid UTF-8: {e}"))?;

    let mut report = parse_claude_usage_json(&stdout_str, observed_at_secs)?;
    report.five_hour_limit_reset_offered = config_dir.is_some_and(limit_reset_offered);
    Ok(report)
}

fn read_bounded<R: Read>(mut reader: R, limit: usize) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take((limit as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed reading subprocess stream: {e}"))?;
    if buf.len() > limit {
        buf.truncate(limit);
    }
    Ok(buf)
}

struct PrivateTempDir {
    path: PathBuf,
}

impl PrivateTempDir {
    fn create() -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();

        for _ in 0..32 {
            let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = base.join(format!("vapor-claude-usage-{pid}-{nanos}-{seq}"));

            let res = create_private_dir(&candidate);
            match res {
                Ok(()) => return Ok(Self { path: candidate }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(format!(
                        "failed to create private temp dir {}: {e}",
                        candidate.display()
                    ));
                }
            }
        }

        Err("failed to allocate unique private temp dir".to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(path)
}

#[cfg(not(unix))]
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir(path)
}

fn verify_zero_cost_invariants(obj: &serde_json::Map<String, Value>) -> Result<(), String> {
    if obj.get("is_error").and_then(Value::as_bool) == Some(true) {
        return Err("Claude /usage JSON reported is_error=true".to_string());
    }

    if let Some(num_turns) = obj.get("num_turns") {
        let ok = match num_turns {
            Value::Null => true,
            Value::Number(n) => {
                n.as_u64() == Some(0) || n.as_i64() == Some(0) || n.as_f64() == Some(0.0)
            }
            _ => false,
        };
        if !ok {
            return Err(format!(
                "zero-turn invariant violated: num_turns={num_turns}"
            ));
        }
    }

    for cost_key in ["total_cost_usd", "cost_usd"] {
        if let Some(cost) = obj.get(cost_key)
            && !is_zero_or_null_nonneg_number(cost)
        {
            return Err(format!("zero-cost invariant violated: {cost_key}={cost}"));
        }
    }

    if let Some(api_ms) = obj.get("duration_api_ms")
        && !is_zero_or_null_nonneg_number(api_ms)
    {
        return Err(format!(
            "zero-API invariant violated: duration_api_ms={api_ms}"
        ));
    }

    for model_key in ["modelUsage", "model_usage"] {
        if let Some(model_usage) = obj.get(model_key) {
            let empty = match model_usage {
                Value::Null => true,
                Value::Object(m) => m.is_empty(),
                Value::Array(a) => a.is_empty(),
                _ => false,
            };
            if !empty {
                return Err(format!(
                    "zero-model-usage invariant violated: {model_key} is non-empty"
                ));
            }
        }
    }

    if let Some(usage) = obj.get("usage") {
        verify_zero_token_usage(usage)?;
    }
    if let Some(msg_usage) = obj.get("message").and_then(|m| m.get("usage")) {
        verify_zero_token_usage(msg_usage)?;
    }

    for token_key in [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "total_tokens",
    ] {
        if let Some(val) = obj.get(token_key)
            && !is_zero_or_null_nonneg_number(val)
        {
            return Err(format!("zero-token invariant violated: {token_key}={val}"));
        }
    }

    Ok(())
}

fn verify_zero_token_usage(usage: &Value) -> Result<(), String> {
    match usage {
        Value::Null => Ok(()),
        Value::Object(map) => {
            for (key, val) in map {
                if val.is_number() && !is_zero_or_null_nonneg_number(val) {
                    return Err(format!("zero-token invariant violated: usage.{key}={val}"));
                }
                if let Value::Object(nested) = val {
                    for (sub_key, sub_val) in nested {
                        if sub_val.is_number() && !is_zero_or_null_nonneg_number(sub_val) {
                            return Err(format!(
                                "zero-token invariant violated: usage.{key}.{sub_key}={sub_val}"
                            ));
                        }
                    }
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn is_zero_or_null_nonneg_number(val: &Value) -> bool {
    match val {
        Value::Null => true,
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                u == 0
            } else if let Some(i) = n.as_i64() {
                i == 0
            } else if let Some(f) = n.as_f64() {
                f.is_finite() && f == 0.0
            } else {
                false
            }
        }
        _ => false,
    }
}

fn collect_usage_text_candidates(objects: &[&serde_json::Map<String, Value>]) -> Vec<String> {
    let mut prioritized = Vec::new();
    let mut fallback = Vec::new();

    for obj in objects {
        let is_result_like = obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "result" || t.contains("local"));

        let mut extracted = Vec::new();
        for key in ["result", "output", "text"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                extracted.push(s.to_string());
            }
        }

        if let Some(content) = obj.get("content") {
            extract_content_strings(content, &mut extracted);
        }
        if let Some(msg) = obj.get("message") {
            if let Some(content) = msg.get("content") {
                extract_content_strings(content, &mut extracted);
            }
            if let Some(text) = msg.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                extracted.push(text.to_string());
            }
        }

        for text in extracted {
            let lower = text.to_ascii_lowercase();
            if is_result_like || lower.contains("current session") || lower.contains("current week")
            {
                prioritized.push(text);
            } else {
                fallback.push(text);
            }
        }
    }

    prioritized.extend(fallback);
    prioritized
}

fn extract_content_strings(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => {
            if !s.trim().is_empty() {
                out.push(s.clone());
            }
        }
        Value::Array(items) => {
            let mut joined = String::new();
            for item in items {
                match item {
                    Value::String(s) => {
                        if !joined.is_empty() {
                            joined.push('\n');
                        }
                        joined.push_str(s);
                    }
                    Value::Object(map) => {
                        for key in ["text", "content", "output"] {
                            if let Some(s) = map.get(key).and_then(Value::as_str) {
                                if !joined.is_empty() {
                                    joined.push('\n');
                                }
                                joined.push_str(s);
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !joined.trim().is_empty() {
                out.push(joined);
            }
        }
        Value::Object(map) => {
            for key in ["text", "content", "output"] {
                if let Some(s) = map.get(key).and_then(Value::as_str)
                    && !s.trim().is_empty()
                {
                    out.push(s.to_string());
                }
            }
        }
        _ => {}
    }
}

fn clean_usage_text(raw: &str) -> String {
    let stripped = strip_ansi(raw);
    let unwrapped = if let Some(start) = stripped.find("<local-command-stdout>") {
        let after = &stripped[start + "<local-command-stdout>".len()..];
        if let Some(end) = after.find("</local-command-stdout>") {
            &after[..end]
        } else {
            after
        }
    } else {
        stripped.as_str()
    };
    unwrapped.replace('\r', "")
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(ch) = chars.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }

    out
}

#[derive(Debug, Default)]
struct ParsedUsageWindows {
    five_hour: Option<QuotaWindow>,
    weekly: Option<QuotaWindow>,
    fable_weekly: Option<QuotaWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageSection {
    FiveHour,
    WeeklyAll,
    WeeklyFable,
    WeeklyModelFallback,
    Other,
}

#[derive(Debug, Default)]
struct SectionAccumulator {
    used: Option<BasisPoints>,
    resets_at_secs: Option<u64>,
}

fn parse_usage_text(text: &str, observed_at_secs: u64) -> ParsedUsageWindows {
    let mut current_section: Option<UsageSection> = None;
    let mut five_hour = SectionAccumulator::default();
    let mut weekly_all = SectionAccumulator::default();
    let mut weekly_fable = SectionAccumulator::default();
    let mut weekly_model_fallback = SectionAccumulator::default();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let (section_change, remainder) = classify_section_header(line);
        let body = if let Some(sec) = section_change {
            current_section = Some(sec);
            remainder
        } else {
            line
        };

        let Some(sec) = current_section else {
            continue;
        };
        if sec == UsageSection::Other || body.is_empty() {
            continue;
        }

        let (acc, span) = match sec {
            UsageSection::FiveHour => (&mut five_hour, FIVE_HOUR_WINDOW_SECS),
            UsageSection::WeeklyAll => (&mut weekly_all, WEEKLY_WINDOW_SECS),
            UsageSection::WeeklyFable => (&mut weekly_fable, WEEKLY_WINDOW_SECS),
            UsageSection::WeeklyModelFallback => (&mut weekly_model_fallback, WEEKLY_WINDOW_SECS),
            UsageSection::Other => continue,
        };

        if acc.used.is_none()
            && let Some(bps) = parse_percent_used(body)
        {
            acc.used = Some(bps);
        }
        if acc.resets_at_secs.is_none()
            && let Some(label) = extract_reset_label(body)
        {
            acc.resets_at_secs = parse_utc_reset_label(label, observed_at_secs, span);
        }
    }

    let to_window = |acc: SectionAccumulator, window_secs: u64| {
        acc.used.map(|used| QuotaWindow {
            used,
            resets_at_secs: acc.resets_at_secs,
            window_secs,
        })
    };

    let fable_weekly = to_window(weekly_fable, WEEKLY_WINDOW_SECS)
        .or_else(|| to_window(weekly_model_fallback, WEEKLY_WINDOW_SECS));

    ParsedUsageWindows {
        five_hour: to_window(five_hour, FIVE_HOUR_WINDOW_SECS),
        weekly: to_window(weekly_all, WEEKLY_WINDOW_SECS),
        fable_weekly,
    }
}

fn classify_section_header(line: &str) -> (Option<UsageSection>, &str) {
    let lower = line.to_ascii_lowercase();

    let prefixes: [(&str, UsageSection); 5] = [
        ("current session", UsageSection::FiveHour),
        ("current week (all models)", UsageSection::WeeklyAll),
        ("current week (fable)", UsageSection::WeeklyFable),
        ("current week (sonnet)", UsageSection::WeeklyModelFallback),
        ("current week (opus)", UsageSection::WeeklyModelFallback),
    ];

    for (prefix, section) in prefixes {
        if lower.starts_with(prefix) {
            let rest = line[prefix.len()..].trim_start();
            let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
            return (Some(section), rest);
        }
    }

    if lower.starts_with("current week (") || lower.starts_with("extra usage") {
        return (Some(UsageSection::Other), "");
    }

    (None, line)
}

fn parse_percent_used(text: &str) -> Option<BasisPoints> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut search_from = 0;

    while let Some(rel) = lower[search_from..].find('%') {
        let pct_idx = search_from + rel;
        let after = lower[pct_idx + 1..].trim_start();
        let is_used = after.starts_with("used")
            && after[4..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());

        if is_used {
            let mut start = pct_idx;
            let mut seen_dot = false;
            while start > 0 {
                let b = bytes[start - 1];
                if b.is_ascii_digit() {
                    start -= 1;
                } else if b == b'.' && !seen_dot {
                    seen_dot = true;
                    start -= 1;
                } else {
                    break;
                }
            }
            if start < pct_idx {
                let num_str = &lower[start..pct_idx];
                if let Some(bps) = parse_percent_to_bps(num_str) {
                    return Some(bps);
                }
            }
        }

        search_from = pct_idx + 1;
    }

    None
}

fn parse_percent_to_bps(num_str: &str) -> Option<BasisPoints> {
    if let Some((int_s, frac_s)) = num_str.split_once('.') {
        if int_s.is_empty() || frac_s.is_empty() || !int_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if !frac_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let int_part: u32 = int_s.parse().ok()?;
        if int_part > 100 {
            return None;
        }
        let frac_bytes = frac_s.as_bytes();
        let tenths = u32::from(frac_bytes[0] - b'0');
        let hundredths = if frac_bytes.len() >= 2 {
            u32::from(frac_bytes[1] - b'0')
        } else {
            0
        };
        let total = int_part * 100 + tenths * 10 + hundredths;
        if total > 10_000 {
            return None;
        }
        Some(BasisPoints(total as u16))
    } else {
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let pct: u32 = num_str.parse().ok()?;
        if pct > 100 {
            return None;
        }
        Some(BasisPoints((pct * 100) as u16))
    }
}

fn extract_reset_label(text: &str) -> Option<&str> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("resets")?;
    let after = &text[idx + "resets".len()..];
    let first = after.chars().next()?;
    if first.is_ascii_alphanumeric() {
        return None;
    }
    let trimmed = after
        .trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '-' || c == '·')
        .trim_end_matches(|c: char| c.is_whitespace() || c == '.' || c == ',');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Parses a UTC reset label from Claude Code `/usage` output into Unix epoch seconds
/// using pure integer Gregorian calendar math.
///
/// Supported label shapes:
/// - `3pm (UTC)` / `9:30am (UTC)`
/// - `Tue at 9:30am (UTC)`
/// - `Nov 28 at 2am (UTC)` / `Dec 10 at 12am (UTC)`
///
/// Rejects non-UTC timezone suffixes, invalid calendar dates (e.g., Feb 29 on a
/// non-leap year), and resolved timestamps more than `span + 3600` seconds away
/// from `observed_at_secs`.
pub(crate) fn parse_utc_reset_label(
    label: &str,
    observed_at_secs: u64,
    span_secs: u64,
) -> Option<u64> {
    if observed_at_secs > MAX_SUPPORTED_EPOCH_SECS {
        return None;
    }

    let core = strip_utc_suffix(label)?;
    if core.is_empty() {
        return None;
    }

    let obs_day = (observed_at_secs / 86_400) as i64;
    let max_ts = observed_at_secs
        .saturating_add(span_secs)
        .saturating_add(RESET_WINDOW_SLACK_SECS);

    let candidate = if let Some(time_secs) = parse_12h_time(core) {
        // Shape A: `3pm (UTC)`, `9:30am (UTC)`
        let mut ts = (obs_day * 86_400) as u64 + time_secs;
        if ts < observed_at_secs {
            ts = ts.checked_add(86_400)?;
        }
        ts
    } else {
        let (date_part, time_part) = split_date_and_time(core)?;
        let time_secs = parse_12h_time(time_part)?;

        if let Some(target_wd) = parse_weekday(date_part) {
            // Shape B: `Tue at 9:30am (UTC)`
            let obs_wd = (obs_day + 4).rem_euclid(7) as u32;
            let delta_days = i64::from((target_wd + 7 - obs_wd) % 7);
            let mut ts = ((obs_day + delta_days) * 86_400) as u64 + time_secs;
            if ts < observed_at_secs {
                ts = ts.checked_add(7 * 86_400)?;
            }
            ts
        } else if let Some((month, day)) = parse_month_day(date_part) {
            // Shape C: `Nov 28 at 2am (UTC)`, `Dec 10 at 12am (UTC)`
            let (obs_year, _, _) = civil_from_days(obs_day);
            let mut resolved = None;
            for year in [obs_year, obs_year + 1] {
                if day == 0 || day > days_in_month(year, month) {
                    continue;
                }
                let days = days_from_civil(year, month, day);
                if days < 0 {
                    continue;
                }
                let ts = (days as u64).checked_mul(86_400)?.checked_add(time_secs)?;
                if ts >= observed_at_secs {
                    resolved = Some(ts);
                    break;
                }
            }
            resolved?
        } else {
            return None;
        }
    };

    if candidate < observed_at_secs || candidate > max_ts {
        return None;
    }

    Some(candidate)
}

fn strip_utc_suffix(label: &str) -> Option<&str> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.ends_with(')') {
        let open = trimmed.rfind('(')?;
        let tz = trimmed[open + 1..trimmed.len() - 1].trim();
        if !tz.eq_ignore_ascii_case("utc") {
            return None;
        }
        return Some(trimmed[..open].trim());
    }

    // Also accept a trailing ` UTC` without parentheses.
    let lower = trimmed.to_ascii_lowercase();
    if let Some(prefix) = lower.strip_suffix(" utc") {
        return Some(trimmed[..prefix.len()].trim());
    }

    None
}

fn split_date_and_time(core: &str) -> Option<(&str, &str)> {
    let lower = core.to_ascii_lowercase();
    if let Some(idx) = lower.find(" at ") {
        let date_part = core[..idx].trim().trim_end_matches(',');
        let time_part = core[idx + 4..].trim();
        if !date_part.is_empty() && !time_part.is_empty() {
            return Some((date_part, time_part));
        }
    }
    if let Some((date_part, time_part)) = core.split_once(',') {
        let date_part = date_part.trim();
        let time_part = time_part.trim();
        if !date_part.is_empty() && !time_part.is_empty() {
            return Some((date_part, time_part));
        }
    }
    None
}

fn parse_12h_time(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.len() < 3 {
        return None;
    }
    let split_at = s.len() - 2;
    if !s.is_char_boundary(split_at) {
        return None;
    }
    let (digits, suffix) = s.split_at(split_at);
    let is_pm = if suffix.eq_ignore_ascii_case("am") {
        false
    } else if suffix.eq_ignore_ascii_case("pm") {
        true
    } else {
        return None;
    };

    let digits = digits.trim();
    let (hour_str, min_str) = match digits.split_once(':') {
        Some((h, m)) => (h, Some(m)),
        None => (digits, None),
    };

    if hour_str.is_empty() || !hour_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hour12: u64 = hour_str.parse().ok()?;
    if !(1..=12).contains(&hour12) {
        return None;
    }

    let minute: u64 = match min_str {
        Some(m) => {
            if m.len() != 2 || !m.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let parsed: u64 = m.parse().ok()?;
            if parsed >= 60 {
                return None;
            }
            parsed
        }
        None => 0,
    };

    let hour24 = match (hour12, is_pm) {
        (12, false) => 0,
        (12, true) => 12,
        (h, false) => h,
        (h, true) => h + 12,
    };

    Some(hour24 * 3_600 + minute * 60)
}

fn parse_weekday(raw: &str) -> Option<u32> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tues" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thur" | "thurs" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => None,
    }
}

fn parse_month_day(raw: &str) -> Option<(u32, u32)> {
    let mut parts = raw.split_whitespace();
    let month_str = parts.next()?;
    let day_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let month = match month_str.to_ascii_lowercase().as_str() {
        "jan" | "january" => 1,
        "feb" | "february" => 2,
        "mar" | "march" => 3,
        "apr" | "april" => 4,
        "may" => 5,
        "jun" | "june" => 6,
        "jul" | "july" => 7,
        "aug" | "august" => 8,
        "sep" | "sept" | "september" => 9,
        "oct" | "october" => 10,
        "nov" | "november" => 11,
        "dec" | "december" => 12,
        _ => return None,
    };

    if day_str.is_empty() || !day_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let day: u32 = day_str.parse().ok()?;
    if !(1..=31).contains(&day) {
        return None;
    }

    Some((month, day))
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days algorithm: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Howard Hinnant's days-to-civil algorithm: returns `(year, month 1..=12, day 1..=31)`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn utc_ts(year: i64, month: u32, day: u32, hour: u64, minute: u64, sec: u64) -> u64 {
        let days = days_from_civil(year, month, day);
        assert!(days >= 0);
        (days as u64) * 86_400 + hour * 3_600 + minute * 60 + sec
    }

    #[test]
    fn utc_reset_label_time_only() {
        let obs = utc_ts(2026, 11, 24, 12, 15, 0);
        assert_eq!(
            parse_utc_reset_label("3pm (UTC)", obs, FIVE_HOUR_WINDOW_SECS),
            Some(utc_ts(2026, 11, 24, 15, 0, 0))
        );

        // Midnight wrap for a 5h window: observed 22:00, resets 1:30am next day.
        let late = utc_ts(2026, 11, 24, 22, 0, 0);
        assert_eq!(
            parse_utc_reset_label("1:30am (UTC)", late, FIVE_HOUR_WINDOW_SECS),
            Some(utc_ts(2026, 11, 25, 1, 30, 0))
        );

        // Rejects non-UTC timezone.
        assert_eq!(
            parse_utc_reset_label("3pm (PST)", obs, FIVE_HOUR_WINDOW_SECS),
            None
        );

        // Rejects timestamp beyond span + 3600s.
        assert_eq!(
            parse_utc_reset_label("11pm (UTC)", obs, FIVE_HOUR_WINDOW_SECS),
            None
        );
    }

    #[test]
    fn utc_reset_label_weekday_and_time() {
        // 2026-11-24 is a Tuesday. Observed Sun 2026-11-22 10:00 UTC -> Tue 2026-11-24 09:30 UTC.
        let obs = utc_ts(2026, 11, 22, 10, 0, 0);
        assert_eq!(
            parse_utc_reset_label("Tue at 9:30am (UTC)", obs, WEEKLY_WINDOW_SECS),
            Some(utc_ts(2026, 11, 24, 9, 30, 0))
        );

        // Same weekday earlier time wraps to next week (+7d, still within 7d + 1h).
        let tue_afternoon = utc_ts(2026, 11, 24, 15, 0, 0);
        assert_eq!(
            parse_utc_reset_label("Tue at 9:30am (UTC)", tue_afternoon, WEEKLY_WINDOW_SECS),
            Some(utc_ts(2026, 12, 1, 9, 30, 0))
        );
    }

    #[test]
    fn utc_reset_label_month_day_and_year_wrap() {
        let obs = utc_ts(2026, 11, 24, 12, 0, 0);
        assert_eq!(
            parse_utc_reset_label("Nov 28 at 2am (UTC)", obs, WEEKLY_WINDOW_SECS),
            Some(utc_ts(2026, 11, 28, 2, 0, 0))
        );

        // Dec -> Jan year-boundary wrap.
        let dec_obs = utc_ts(2026, 12, 29, 10, 0, 0);
        assert_eq!(
            parse_utc_reset_label("Jan 3 at 12am (UTC)", dec_obs, WEEKLY_WINDOW_SECS),
            Some(utc_ts(2027, 1, 3, 0, 0, 0))
        );

        // Label more than 7d + 1h away is rejected.
        assert_eq!(
            parse_utc_reset_label("Dec 10 at 12am (UTC)", obs, WEEKLY_WINDOW_SECS),
            None
        );
    }

    #[test]
    fn utc_reset_label_leap_day_feb_29() {
        // 2028 is a leap year.
        let leap_obs = utc_ts(2028, 2, 26, 12, 0, 0);
        assert_eq!(
            parse_utc_reset_label("Feb 29 at 2am (UTC)", leap_obs, WEEKLY_WINDOW_SECS),
            Some(utc_ts(2028, 2, 29, 2, 0, 0))
        );

        // 2027 is NOT a leap year -> Feb 29 must be rejected.
        let non_leap_obs = utc_ts(2027, 2, 26, 12, 0, 0);
        assert_eq!(
            parse_utc_reset_label("Feb 29 at 2am (UTC)", non_leap_obs, WEEKLY_WINDOW_SECS),
            None
        );
    }

    #[test]
    fn zero_turn_and_zero_cost_guards_reject_billable_payloads() {
        let obs = utc_ts(2026, 11, 24, 12, 0, 0);
        let base_text = "Current session: 10% used · resets 3pm (UTC)\nCurrent week (all models): 20% used · resets Nov 28 at 2am (UTC)";

        let with_turn = json!({
            "type": "result",
            "num_turns": 1,
            "total_cost_usd": 0.0,
            "duration_api_ms": 0,
            "modelUsage": {},
            "result": base_text
        })
        .to_string();
        assert!(parse_claude_usage_json(&with_turn, obs).is_err());

        let with_cost = json!({
            "type": "result",
            "num_turns": 0,
            "total_cost_usd": 0.01,
            "duration_api_ms": 0,
            "modelUsage": {},
            "result": base_text
        })
        .to_string();
        assert!(parse_claude_usage_json(&with_cost, obs).is_err());

        let with_api_ms = json!({
            "type": "result",
            "num_turns": 0,
            "total_cost_usd": 0.0,
            "duration_api_ms": 50,
            "modelUsage": {},
            "result": base_text
        })
        .to_string();
        assert!(parse_claude_usage_json(&with_api_ms, obs).is_err());

        let with_model_usage = json!({
            "type": "result",
            "num_turns": 0,
            "total_cost_usd": 0.0,
            "duration_api_ms": 0,
            "modelUsage": { "claude-sonnet": { "inputTokens": 1 } },
            "result": base_text
        })
        .to_string();
        assert!(parse_claude_usage_json(&with_model_usage, obs).is_err());

        let with_tokens = json!({
            "type": "result",
            "num_turns": 0,
            "total_cost_usd": 0.0,
            "duration_api_ms": 0,
            "usage": { "input_tokens": 5, "output_tokens": 0 },
            "result": base_text
        })
        .to_string();
        assert!(parse_claude_usage_json(&with_tokens, obs).is_err());
    }

    #[test]
    fn parses_object_and_array_payloads_with_fable_and_earned_reset_thresholds() {
        let obs = utc_ts(2026, 11, 24, 12, 0, 0);

        // >= 98% AND > 24h left -> earned_reset_available = true.
        let array_payload = json!([
            {"type": "system", "subtype": "init"},
            {
                "type": "user",
                "message": {
                    "role": "user",
                    "content": "<local-command-stdout>\u{1b}[1mCurrent session:\u{1b}[0m 42% used · resets 3pm (UTC)\nCurrent week (all models): 98% used · resets Nov 28 at 2am (UTC)\nCurrent week (fable): 15% used · resets Nov 28 at 2am (UTC)</local-command-stdout>"
                }
            },
            {
                "type": "result",
                "num_turns": 0,
                "total_cost_usd": 0.0,
                "duration_api_ms": 0,
                "modelUsage": {},
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            }
        ])
        .to_string();

        let report = parse_claude_usage_json(&array_payload, obs).expect("valid array payload");
        assert_eq!(report.snapshot.observed_at_secs, obs);
        assert_eq!(
            report.snapshot.five_hour,
            Some(QuotaWindow {
                used: BasisPoints(4_200),
                resets_at_secs: Some(utc_ts(2026, 11, 24, 15, 0, 0)),
                window_secs: FIVE_HOUR_WINDOW_SECS,
            })
        );
        assert_eq!(
            report.snapshot.weekly,
            Some(QuotaWindow {
                used: BasisPoints(9_800),
                resets_at_secs: Some(utc_ts(2026, 11, 28, 2, 0, 0)),
                window_secs: WEEKLY_WINDOW_SECS,
            })
        );
        assert_eq!(
            report.fable_weekly,
            Some(QuotaWindow {
                used: BasisPoints(1_500),
                resets_at_secs: Some(utc_ts(2026, 11, 28, 2, 0, 0)),
                window_secs: WEEKLY_WINDOW_SECS,
            })
        );
        // `/usage` alone never guesses `earned_reset_available = true`; it only marks
        // the snapshot as a weekly-exhausted candidate for browser verification.
        assert!(!report.snapshot.earned_reset_available);
        assert!(is_weekly_reset_candidate(&report.snapshot, obs));

        // 98% used but < 24h left -> not a weekly reset candidate.
        let soon_payload = json!({
            "type": "result",
            "num_turns": 0,
            "total_cost_usd": 0,
            "result": "Current session: 10% used · resets 3pm (UTC)\nCurrent week (all models): 98% used · resets Nov 25 at 11am (UTC)"
        })
        .to_string();
        let soon_report = parse_claude_usage_json(&soon_payload, obs).expect("valid soon payload");
        assert!(!soon_report.snapshot.earned_reset_available);
        assert!(!is_weekly_reset_candidate(&soon_report.snapshot, obs));

        // 97% used with > 24h left -> not a weekly reset candidate.
        let below_pct_payload = json!({
            "type": "result",
            "num_turns": 0,
            "total_cost_usd": 0,
            "result": "Current session: 10% used · resets 3pm (UTC)\nCurrent week (all models): 97% used · resets Nov 28 at 2am (UTC)"
        })
        .to_string();
        let below_pct_report =
            parse_claude_usage_json(&below_pct_payload, obs).expect("valid 97% payload");
        assert!(!below_pct_report.snapshot.earned_reset_available);
        assert!(!is_weekly_reset_candidate(&below_pct_report.snapshot, obs));
    }

    #[test]
    fn limit_reset_offered_reads_growthbook_flag_safely() {
        let dir = PrivateTempDir::create().expect("temp dir");
        assert!(!limit_reset_offered(dir.path()));

        let claude_json = dir.path().join(".claude.json");
        fs::write(
            &claude_json,
            r#"{"cachedGrowthBookFeatures":{"tengu_cedar_ember":{"enabled":false}}}"#,
        )
        .expect("write false");
        assert!(!limit_reset_offered(dir.path()));

        fs::write(
            &claude_json,
            r#"{"cachedGrowthBookFeatures":{"tengu_cedar_ember":{"enabled":true}}}"#,
        )
        .expect("write true");
        assert!(limit_reset_offered(dir.path()));
    }

    #[cfg(unix)]
    #[test]
    fn probe_claude_usage_sync_invokes_mock_binary_with_strict_flags_and_env() {
        use std::os::unix::fs::PermissionsExt;

        let fixture_dir = PrivateTempDir::create().expect("fixture dir");
        let config_dir = fixture_dir.path().join("cfg");
        fs::create_dir(&config_dir).expect("create config dir");
        fs::write(
            config_dir.join(".claude.json"),
            r#"{"cachedGrowthBookFeatures":{"tengu_cedar_ember":{"enabled":true}}}"#,
        )
        .expect("write .claude.json");

        let mock_bin = fixture_dir.path().join("mock-claude.sh");
        let script = r#"#!/bin/sh
set -eu
if [ "${TZ:-}" != "UTC" ]; then
  echo "bad TZ=${TZ:-}" >&2
  exit 11
fi
if [ -z "${CLAUDE_CONFIG_DIR:-}" ]; then
  echo "missing CLAUDE_CONFIG_DIR" >&2
  exit 12
fi
if [ "$#" -ne 22 ]; then
  echo "unexpected argc=$#" >&2
  exit 13
fi
# Verify key safety flags are present in order.
[ "$1" = "--setting-sources" ]
[ "$2" = "" ]
[ "$3" = "--safe-mode" ]
[ "$4" = "--restricted" ]
[ "$5" = "--tools" ]
[ "$6" = "" ]
[ "$7" = "--disallowedTools" ]
[ "$8" = "mcp__*" ]
[ "$9" = "--strict-mcp-config" ]
[ "${10}" = "--mcp-config" ]
[ "${11}" = '{"mcpServers":{}}' ]
[ "${12}" = "--settings" ]
[ "${13}" = '{"disableAllHooks":true}' ]
[ "${14}" = "--prompt-suggestions" ]
[ "${15}" = "false" ]
[ "${16}" = "--no-session-persistence" ]
[ "${17}" = "--output-format" ]
[ "${18}" = "json" ]
[ "${19}" = "--max-turns" ]
[ "${20}" = "0" ]
[ "${21}" = "-p" ]
[ "${22}" = "/usage" ]

printf '%s\n' '{"type":"result","num_turns":0,"total_cost_usd":0,"duration_api_ms":0,"modelUsage":{},"usage":{"input_tokens":0,"output_tokens":0},"result":"Current session: 25% used · resets 3pm (UTC)\nCurrent week (all models): 99% used · resets Nov 28 at 2am (UTC)\nCurrent week (sonnet): 30% used · resets Nov 28 at 2am (UTC)"}'
"#;
        fs::write(&mock_bin, script).expect("write mock script");
        let mut perms = fs::metadata(&mock_bin).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_bin, perms).expect("chmod");

        let obs = utc_ts(2026, 11, 24, 12, 0, 0);
        let report = probe_claude_usage_sync(
            mock_bin.to_str().expect("utf8 path"),
            Some(&config_dir),
            obs,
            Duration::from_secs(5),
        )
        .expect("probe should succeed");

        assert!(report.five_hour_limit_reset_offered);
        assert!(!report.snapshot.earned_reset_available);
        assert!(is_weekly_reset_candidate(&report.snapshot, obs));
        assert_eq!(
            report.snapshot.five_hour.as_ref().map(|w| w.used),
            Some(BasisPoints(2_500))
        );
        assert_eq!(
            report.snapshot.weekly.as_ref().map(|w| w.used),
            Some(BasisPoints(9_900))
        );
        assert_eq!(
            report.fable_weekly.as_ref().map(|w| w.used),
            Some(BasisPoints(3_000))
        );
    }

    proptest! {
        #[test]
        fn parse_claude_usage_json_never_panics_and_bounds_used_bps(
            raw in ".*",
            obs in any::<u64>(),
        ) {
            if let Ok(report) = parse_claude_usage_json(&raw, obs) {
                if let Some(w) = report.snapshot.five_hour {
                    prop_assert!(w.used.0 <= 10_000);
                }
                if let Some(w) = report.snapshot.weekly {
                    prop_assert!(w.used.0 <= 10_000);
                }
                if let Some(w) = report.fable_weekly {
                    prop_assert!(w.used.0 <= 10_000);
                }
            }
        }

        #[test]
        fn parse_utc_reset_label_never_panics_and_respects_span(
            label in ".*",
            obs in any::<u64>(),
            span in 0u64..=(30 * 86_400),
        ) {
            if let Some(ts) = parse_utc_reset_label(&label, obs, span) {
                prop_assert!(ts >= obs);
                prop_assert!(ts.saturating_sub(obs) <= span.saturating_add(RESET_WINDOW_SLACK_SECS));
            }
        }
    }
}
