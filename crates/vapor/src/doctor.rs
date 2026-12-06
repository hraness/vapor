//! Full-stack observability command (`vapor doctor [--json]`).
//!
//! Probes `vapord`, `rex`, `vapor-browser`, and `Vapor.app` concurrently and
//! produces a structured [`DoctorReport`] that can be rendered as a crisp status
//! table or pretty JSON.

use crate::client::{
    DAEMON_URL_ENV, DEFAULT_DAEMON_URL, DaemonEndpoint, http_request_async_with_timeout,
};
use crate::rex::{RexEnv, find_rex_binary};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;
use vapor_proto::{
    AccountReadiness, HealthResponse, PluginInfo, PoolSnapshot, TaskRecord, TaskState,
};

/// Default `vapor-browser` daemon URL when `VAPOR_BROWSER_URL` is unset.
pub const DEFAULT_BROWSER_URL: &str = "http://127.0.0.1:7846";

/// Environment variable overriding the `vapor-browser` URL.
pub const BROWSER_URL_ENV: &str = "VAPOR_BROWSER_URL";

/// Maximum age (seconds) for an account's `UsageSnapshot` to be considered fresh.
pub const USAGE_FRESH_SECS: u64 = 15 * 60;

/// Maximum number of recent error/warn log lines included in `vapor_mac.recent_issues`.
pub const MAX_RECENT_LOG_ISSUES: usize = 10;

const VAPORD_TIMEOUT: Duration = Duration::from_millis(2000);
const BROWSER_TIMEOUT: Duration = Duration::from_millis(1500);
const REX_CMD_TIMEOUT: Duration = Duration::from_secs(3);

/// Health status marker for a component or overall report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

impl CheckStatus {
    /// Returns the Unicode status symbol (`✓`, `⚠`, or `✗`).
    pub fn marker(self) -> &'static str {
        match self {
            Self::Ok => "✓",
            Self::Warn => "⚠",
            Self::Error => "✗",
        }
    }
}

/// Top-level structured report produced by `vapor doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub checked_at_secs: u64,
    pub overall: CheckStatus,
    pub vapord: VapordReport,
    pub rex: RexReport,
    pub vapor_browser: VaporBrowserReport,
    pub vapor_mac: VaporMacReport,
}

/// Account readiness and usage-freshness counts from `GET /v1/snapshot`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AccountCounts {
    pub total: usize,
    pub ready: usize,
    pub limited: usize,
    pub held: usize,
    pub signed_out: usize,
    pub fresh_usage: usize,
}

/// Dispatched task counts from `GET /v1/tasks`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TaskCounts {
    pub active: usize,
    pub total: usize,
}

/// Loaded plugin summary from `GET /v1/plugins`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoadedPlugin {
    pub name: String,
    pub mode: String,
    pub enabled: bool,
}

/// Health and runtime summary for `vapord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VapordReport {
    pub url: String,
    pub status: CheckStatus,
    pub ok: bool,
    pub version: Option<String>,
    pub accounts: Option<AccountCounts>,
    pub active_leases: Option<usize>,
    pub tasks: Option<TaskCounts>,
    pub plugins: Vec<LoadedPlugin>,
    pub error: Option<String>,
}

/// Discovery and live session summary for `rex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RexReport {
    pub status: CheckStatus,
    pub binary: Option<String>,
    pub inside_rex: bool,
    pub live_sessions: Option<usize>,
    pub error: Option<String>,
}

/// Health and open tab summary for `vapor-browser`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VaporBrowserReport {
    pub url: String,
    pub status: CheckStatus,
    pub ok: bool,
    pub version: Option<String>,
    pub open_tabs: Option<usize>,
    pub error: Option<String>,
}

/// Recent warning/error log entry from `vapor-mac.jsonl` or `vapord.log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LogIssue {
    pub source: String,
    pub level: String,
    pub line: String,
}

/// Bundle, process, state-file, and log summary for `Vapor.app` (`vapor-mac`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VaporMacReport {
    pub status: CheckStatus,
    pub app_installed: bool,
    pub app_path: Option<String>,
    pub running: bool,
    pub state_path: String,
    pub state_timestamp: Option<String>,
    pub recent_issues: Vec<LogIssue>,
}

/// Collects a full-stack [`DoctorReport`] using environment defaults.
pub async fn collect_doctor_report() -> DoctorReport {
    let checked_at_secs = now_secs();
    let vapord_url = env::var(DAEMON_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_DAEMON_URL.to_string());
    let browser_url = env::var(BROWSER_URL_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BROWSER_URL.to_string());
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let (vapord, rex, vapor_browser, vapor_mac) = tokio::join!(
        probe_vapord(&vapord_url, checked_at_secs),
        probe_rex(),
        probe_vapor_browser(&browser_url),
        probe_vapor_mac(&home),
    );

    let overall = compute_overall_status(&vapord, &rex, &vapor_browser, &vapor_mac);
    DoctorReport {
        checked_at_secs,
        overall,
        vapord,
        rex,
        vapor_browser,
        vapor_mac,
    }
}

/// Computes the aggregate [`CheckStatus`] across all components.
pub fn compute_overall_status(
    vapord: &VapordReport,
    rex: &RexReport,
    vapor_browser: &VaporBrowserReport,
    vapor_mac: &VaporMacReport,
) -> CheckStatus {
    if vapord.status == CheckStatus::Error {
        return CheckStatus::Error;
    }
    if matches!(
        (
            vapord.status,
            rex.status,
            vapor_browser.status,
            vapor_mac.status
        ),
        (
            CheckStatus::Ok,
            CheckStatus::Ok,
            CheckStatus::Ok,
            CheckStatus::Ok
        )
    ) {
        CheckStatus::Ok
    } else {
        CheckStatus::Warn
    }
}

async fn probe_vapord(url: &str, now_secs: u64) -> VapordReport {
    let endpoint = match DaemonEndpoint::parse(url) {
        Ok(ep) => ep,
        Err(err) => {
            return VapordReport {
                url: url.to_string(),
                status: CheckStatus::Error,
                ok: false,
                version: None,
                accounts: None,
                active_leases: None,
                tasks: None,
                plugins: Vec::new(),
                error: Some(err),
            };
        }
    };

    let health_resp =
        match http_request_async_with_timeout(&endpoint, "GET", "/v1/health", None, VAPORD_TIMEOUT)
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => {
                match parse_health_response(&resp.body) {
                    Ok(h) => h,
                    Err(err) => {
                        return VapordReport {
                            url: url.to_string(),
                            status: CheckStatus::Error,
                            ok: false,
                            version: None,
                            accounts: None,
                            active_leases: None,
                            tasks: None,
                            plugins: Vec::new(),
                            error: Some(err),
                        };
                    }
                }
            }
            Ok(resp) => {
                return VapordReport {
                    url: url.to_string(),
                    status: CheckStatus::Error,
                    ok: false,
                    version: None,
                    accounts: None,
                    active_leases: None,
                    tasks: None,
                    plugins: Vec::new(),
                    error: Some(format!("/v1/health returned HTTP {}", resp.status)),
                };
            }
            Err(err) => {
                return VapordReport {
                    url: url.to_string(),
                    status: CheckStatus::Error,
                    ok: false,
                    version: None,
                    accounts: None,
                    active_leases: None,
                    tasks: None,
                    plugins: Vec::new(),
                    error: Some(err),
                };
            }
        };

    let ok = health_resp.status.eq_ignore_ascii_case("ok");
    let version = Some(health_resp.version);

    let (snap_res, tasks_res, plugins_res) = tokio::join!(
        http_request_async_with_timeout(&endpoint, "GET", "/v1/snapshot", None, VAPORD_TIMEOUT),
        http_request_async_with_timeout(&endpoint, "GET", "/v1/tasks", None, VAPORD_TIMEOUT),
        http_request_async_with_timeout(&endpoint, "GET", "/v1/plugins", None, VAPORD_TIMEOUT),
    );

    let mut sub_errors: Vec<String> = Vec::new();

    let (accounts, active_leases) = match snap_res {
        Ok(resp) if (200..300).contains(&resp.status) => {
            match serde_json::from_slice::<PoolSnapshot>(&resp.body) {
                Ok(snap) => {
                    let (counts, leases) = summarize_snapshot(&snap, now_secs, USAGE_FRESH_SECS);
                    (Some(counts), Some(leases))
                }
                Err(e) => {
                    sub_errors.push(format!("invalid /v1/snapshot JSON: {e}"));
                    (None, None)
                }
            }
        }
        Ok(resp) => {
            sub_errors.push(format!("/v1/snapshot returned HTTP {}", resp.status));
            (None, None)
        }
        Err(e) => {
            sub_errors.push(format!("/v1/snapshot failed: {e}"));
            (None, None)
        }
    };

    let tasks = match tasks_res {
        Ok(resp) if (200..300).contains(&resp.status) => {
            match serde_json::from_slice::<Vec<TaskRecord>>(&resp.body) {
                Ok(list) => Some(summarize_tasks(&list)),
                Err(e) => {
                    sub_errors.push(format!("invalid /v1/tasks JSON: {e}"));
                    None
                }
            }
        }
        Ok(resp) => {
            sub_errors.push(format!("/v1/tasks returned HTTP {}", resp.status));
            None
        }
        Err(e) => {
            sub_errors.push(format!("/v1/tasks failed: {e}"));
            None
        }
    };

    let plugins = match plugins_res {
        Ok(resp) if (200..300).contains(&resp.status) => match parse_plugins_json(&resp.body) {
            Ok(list) => list
                .into_iter()
                .map(|p| LoadedPlugin {
                    name: p.name,
                    mode: p.mode,
                    enabled: p.enabled,
                })
                .collect(),
            Err(e) => {
                sub_errors.push(format!("invalid /v1/plugins JSON: {e}"));
                Vec::new()
            }
        },
        Ok(resp) => {
            sub_errors.push(format!("/v1/plugins returned HTTP {}", resp.status));
            Vec::new()
        }
        Err(e) => {
            sub_errors.push(format!("/v1/plugins failed: {e}"));
            Vec::new()
        }
    };

    let error = if sub_errors.is_empty() {
        None
    } else {
        Some(sub_errors.join("; "))
    };
    let status = if !ok {
        CheckStatus::Error
    } else if error.is_some() {
        CheckStatus::Warn
    } else {
        CheckStatus::Ok
    };

    VapordReport {
        url: url.to_string(),
        status,
        ok,
        version,
        accounts,
        active_leases,
        tasks,
        plugins,
        error,
    }
}

async fn probe_rex() -> RexReport {
    let inside_rex = RexEnv::detect().is_inside_rex();
    let Some(binary) = find_rex_binary() else {
        return RexReport {
            status: CheckStatus::Warn,
            binary: None,
            inside_rex,
            live_sessions: None,
            error: Some("rex binary not found in PATH or Rex.app".to_string()),
        };
    };

    let binary_str = binary.display().to_string();
    let mut cmd = Command::new(&binary);
    cmd.args([
        "session",
        "ls",
        "--json",
        "--autostart=false",
        "--timeout=2s",
    ]);
    cmd.kill_on_drop(true);

    let output = match tokio::time::timeout(REX_CMD_TIMEOUT, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(err)) => {
            return RexReport {
                status: CheckStatus::Warn,
                binary: Some(binary_str),
                inside_rex,
                live_sessions: None,
                error: Some(format!("failed to invoke rex: {err}")),
            };
        }
        Err(_) => {
            return RexReport {
                status: CheckStatus::Warn,
                binary: Some(binary_str),
                inside_rex,
                live_sessions: None,
                error: Some("rex session ls timed out".to_string()),
            };
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            format!("rex exited with {}", output.status)
        } else {
            stderr.lines().next().unwrap_or(&stderr).to_string()
        };
        return RexReport {
            status: CheckStatus::Warn,
            binary: Some(binary_str),
            inside_rex,
            live_sessions: None,
            error: Some(detail),
        };
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_rex_session_count(&stdout) {
        Ok(count) => RexReport {
            status: CheckStatus::Ok,
            binary: Some(binary_str),
            inside_rex,
            live_sessions: Some(count),
            error: None,
        },
        Err(err) => RexReport {
            status: CheckStatus::Warn,
            binary: Some(binary_str),
            inside_rex,
            live_sessions: None,
            error: Some(err),
        },
    }
}

async fn probe_vapor_browser(url: &str) -> VaporBrowserReport {
    let endpoint = match DaemonEndpoint::parse(url) {
        Ok(ep) => ep,
        Err(err) => {
            return VaporBrowserReport {
                url: url.to_string(),
                status: CheckStatus::Warn,
                ok: false,
                version: None,
                open_tabs: None,
                error: Some(err),
            };
        }
    };

    let health =
        match http_request_async_with_timeout(&endpoint, "GET", "/health", None, BROWSER_TIMEOUT)
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => parse_health_response(&resp.body),
            Ok(resp) => Err(format!("/health returned HTTP {}", resp.status)),
            Err(err) => Err(err),
        };

    let health = match health {
        Ok(h) => h,
        Err(err) => {
            return VaporBrowserReport {
                url: url.to_string(),
                status: CheckStatus::Warn,
                ok: false,
                version: None,
                open_tabs: None,
                error: Some(err),
            };
        }
    };

    let ok = health.status.eq_ignore_ascii_case("ok");
    let version = Some(health.version);

    let rpc_body = br#"{"listTabs":{}}"#;
    let (open_tabs, rpc_error) = match http_request_async_with_timeout(
        &endpoint,
        "POST",
        "/rpc",
        Some(rpc_body),
        BROWSER_TIMEOUT,
    )
    .await
    {
        Ok(resp) if (200..300).contains(&resp.status) => {
            match parse_browser_list_tabs(&resp.body) {
                Ok(n) => (Some(n), None),
                Err(e) => (None, Some(e)),
            }
        }
        Ok(resp) => (None, Some(format!("/rpc returned HTTP {}", resp.status))),
        Err(e) => (None, Some(e)),
    };

    let status = if ok && rpc_error.is_none() {
        CheckStatus::Ok
    } else {
        CheckStatus::Warn
    };

    VaporBrowserReport {
        url: url.to_string(),
        status,
        ok,
        version,
        open_tabs,
        error: rpc_error,
    }
}

async fn probe_vapor_mac(home: &Path) -> VaporMacReport {
    let system_app = PathBuf::from("/Applications/Vapor.app");
    let user_app = home.join("Applications").join("Vapor.app");
    let app_path = find_vapor_app(&[system_app, user_app]);
    let app_installed = app_path.is_some();

    let running = check_vapor_mac_running().await;

    let logs_dir = home.join("Library").join("Logs");
    let state_path = logs_dir.join("vapor-mac-state.json");
    let state_timestamp = read_state_timestamp(&state_path);

    let mac_log_path = logs_dir.join("vapor-mac.jsonl");
    let vapord_log_path = logs_dir.join("vapord.log");

    let mut issues = Vec::new();
    if let Ok(content) = fs::read_to_string(&mac_log_path) {
        issues.extend(tail_jsonl_issues(
            &content,
            "vapor-mac.jsonl",
            MAX_RECENT_LOG_ISSUES,
        ));
    }
    if let Ok(content) = fs::read_to_string(&vapord_log_path) {
        issues.extend(tail_plain_log_issues(
            &content,
            "vapord.log",
            MAX_RECENT_LOG_ISSUES,
        ));
    }
    if issues.len() > MAX_RECENT_LOG_ISSUES {
        let start = issues.len() - MAX_RECENT_LOG_ISSUES;
        issues.drain(..start);
    }

    let status = if app_installed && running {
        CheckStatus::Ok
    } else {
        CheckStatus::Warn
    };

    VaporMacReport {
        status,
        app_installed,
        app_path: app_path.map(|p| p.display().to_string()),
        running,
        state_path: state_path.display().to_string(),
        state_timestamp,
        recent_issues: issues,
    }
}

async fn check_vapor_mac_running() -> bool {
    let mut cmd = Command::new("pgrep");
    cmd.args(["-x", "Vapor"]);
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(2), cmd.output()).await {
        Ok(Ok(out)) => out.status.success(),
        _ => false,
    }
}

fn find_vapor_app(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.exists()).cloned()
}

fn read_state_timestamp(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    if let Some(ts) = extract_state_timestamp(&raw) {
        return Some(ts);
    }
    let mtime = fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(format!("mtime:{mtime}"))
}

/// Pure helper: parses `GET /v1/health` or `GET /health` JSON bodies.
pub fn parse_health_response(body: &[u8]) -> Result<HealthResponse, String> {
    if body.is_empty() {
        return Ok(HealthResponse {
            status: "ok".to_string(),
            version: "unknown".to_string(),
        });
    }
    if let Ok(parsed) = serde_json::from_slice::<HealthResponse>(body) {
        return Ok(parsed);
    }
    let val: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid health JSON: {e}"))?;
    let status = val
        .get("status")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            val.get("ok")
                .and_then(Value::as_bool)
                .map(|b| if b { "ok" } else { "error" }.to_string())
        })
        .unwrap_or_else(|| "ok".to_string());
    let version = val
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    Ok(HealthResponse { status, version })
}

/// Pure helper: summarizes account readiness, fresh usage count, and active leases from a `PoolSnapshot`.
pub fn summarize_snapshot(
    snapshot: &PoolSnapshot,
    now_secs: u64,
    fresh_window_secs: u64,
) -> (AccountCounts, usize) {
    let mut counts = AccountCounts {
        total: snapshot.accounts.len(),
        ..AccountCounts::default()
    };

    for acc in &snapshot.accounts {
        match acc.readiness {
            AccountReadiness::Ready => counts.ready += 1,
            AccountReadiness::Limited { .. } => counts.limited += 1,
            AccountReadiness::Held { .. } => counts.held += 1,
            AccountReadiness::SignedOut => counts.signed_out += 1,
        }
        if let Some(ref usage) = acc.usage
            && usage.observed_at_secs > 0
            && now_secs.saturating_sub(usage.observed_at_secs) <= fresh_window_secs
        {
            counts.fresh_usage += 1;
        }
    }

    let active_leases = snapshot
        .leases
        .iter()
        .filter(|lease| lease.expires_at_secs > now_secs)
        .count();

    (counts, active_leases)
}

/// Pure helper: summarizes active vs total tasks from `GET /v1/tasks`.
pub fn summarize_tasks(tasks: &[TaskRecord]) -> TaskCounts {
    let active = tasks
        .iter()
        .filter(|t| !matches!(t.state, TaskState::Exited | TaskState::Failed))
        .count();
    TaskCounts {
        active,
        total: tasks.len(),
    }
}

/// Pure helper: parses `GET /v1/plugins` response (either raw array or `{"plugins":[...]}`).
pub fn parse_plugins_json(body: &[u8]) -> Result<Vec<PluginInfo>, String> {
    if body.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(list) = serde_json::from_slice::<Vec<PluginInfo>>(body) {
        return Ok(list);
    }
    #[derive(Deserialize)]
    struct Wrapper {
        plugins: Vec<PluginInfo>,
    }
    serde_json::from_slice::<Wrapper>(body)
        .map(|w| w.plugins)
        .map_err(|e| format!("invalid plugins JSON: {e}"))
}

/// Pure helper: parses `rex session ls --json` output and returns the live session count.
pub fn parse_rex_session_count(raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    let val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("invalid rex sessions JSON: {e}"))?;
    if let Some(arr) = val.as_array() {
        Ok(arr.len())
    } else if let Some(arr) = val.get("sessions").and_then(Value::as_array) {
        Ok(arr.len())
    } else {
        Ok(0)
    }
}

/// Pure helper: parses `vapor-browser` `POST /rpc {"listTabs":{}}` response into an open tab count.
pub fn parse_browser_list_tabs(body: &[u8]) -> Result<usize, String> {
    let val: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid listTabs JSON: {e}"))?;
    if let Some(ok) = val.get("ok").and_then(Value::as_bool)
        && !ok
    {
        let err = val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("listTabs RPC returned ok=false");
        return Err(err.to_string());
    }
    if let Some(arr) = val.get("data").and_then(Value::as_array) {
        return Ok(arr.len());
    }
    if let Some(arr) = val.as_array() {
        return Ok(arr.len());
    }
    if let Some(arr) = val.get("tabs").and_then(Value::as_array) {
        return Ok(arr.len());
    }
    Err("unexpected listTabs response shape".to_string())
}

/// Pure helper: extracts a timestamp field from `vapor-mac-state.json`.
pub fn extract_state_timestamp(raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    for key in [
        "timestamp",
        "updated_at",
        "updatedAt",
        "generated_at",
        "generatedAt",
        "saved_at",
        "savedAt",
        "ts",
    ] {
        if let Some(v) = val.get(key) {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_string());
            }
            if let Some(n) = v.as_u64() {
                return Some(n.to_string());
            }
            if let Some(n) = v.as_f64() {
                return Some(format!("{n:.0}"));
            }
        }
    }
    None
}

/// Pure helper: tails up to `max` recent error/warn entries from a JSONL log file.
pub fn tail_jsonl_issues(content: &str, source: &str, max: usize) -> Vec<LogIssue> {
    if max == 0 {
        return Vec::new();
    }
    let mut matched = Vec::new();
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let level = val
                .get("level")
                .or_else(|| val.get("severity"))
                .and_then(Value::as_str)
                .map(str::to_ascii_lowercase);
            let Some(level_norm) = level.as_deref().and_then(normalize_issue_level) else {
                continue;
            };
            let ts = val
                .get("ts")
                .or_else(|| val.get("timestamp"))
                .or_else(|| val.get("time"))
                .and_then(Value::as_str);
            let msg = val
                .get("message")
                .or_else(|| val.get("msg"))
                .or_else(|| val.get("error"))
                .or_else(|| val.get("event"))
                .and_then(Value::as_str)
                .unwrap_or(trimmed);
            let formatted = match ts {
                Some(t) if !t.is_empty() => format!("{t} {msg}"),
                _ => msg.to_string(),
            };
            matched.push(LogIssue {
                source: source.to_string(),
                level: level_norm.to_string(),
                line: truncate_log_line(&formatted, 160),
            });
        } else if let Some(level_norm) = detect_plain_log_level(trimmed) {
            matched.push(LogIssue {
                source: source.to_string(),
                level: level_norm.to_string(),
                line: truncate_log_line(trimmed, 160),
            });
        }
    }
    if matched.len() > max {
        let start = matched.len() - max;
        matched.drain(..start);
    }
    matched
}

/// Pure helper: tails up to `max` recent error/warn lines from a plain-text log file.
pub fn tail_plain_log_issues(content: &str, source: &str, max: usize) -> Vec<LogIssue> {
    if max == 0 {
        return Vec::new();
    }
    let mut matched = Vec::new();
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(level_norm) = detect_plain_log_level(trimmed) {
            matched.push(LogIssue {
                source: source.to_string(),
                level: level_norm.to_string(),
                line: truncate_log_line(trimmed, 160),
            });
        }
    }
    if matched.len() > max {
        let start = matched.len() - max;
        matched.drain(..start);
    }
    matched
}

fn normalize_issue_level(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "error" | "err" | "fatal" | "critical" | "crit" => Some("error"),
        "warn" | "warning" => Some("warn"),
        _ => None,
    }
}

fn detect_plain_log_level(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    if contains_token(&lower, "error")
        || contains_token(&lower, "fatal")
        || contains_token(&lower, "panic")
        || lower.contains("failed:")
        || lower.contains("failed to ")
    {
        Some("error")
    } else if contains_token(&lower, "warn") || contains_token(&lower, "warning") {
        Some("warn")
    } else {
        None
    }
}

fn contains_token(haystack: &str, needle: &str) -> bool {
    let mut search_from = 0;
    while let Some(pos) = haystack[search_from..].find(needle) {
        let abs = search_from + pos;
        let before_ok = abs == 0 || !haystack.as_bytes()[abs - 1].is_ascii_alphanumeric();
        let after = abs + needle.len();
        let after_ok =
            after >= haystack.len() || !haystack.as_bytes()[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        search_from = abs + needle.len();
    }
    false
}

fn truncate_log_line(line: &str, max_chars: usize) -> String {
    let mut chars = line.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Formats a [`DoctorReport`] as a crisp, scannable status table with ✓ / ⚠ / ✗ markers.
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("Vapor Doctor ({})\n", report.overall.marker()));

    // vapord
    let vapord_detail = if report.vapord.ok {
        let ver = report.vapord.version.as_deref().unwrap_or("unknown");
        let mut parts = vec![format!("v{ver}"), report.vapord.url.clone()];
        if let Some(ref acc) = report.vapord.accounts {
            parts.push(format!(
                "accounts: {} ready / {} limited / {} held / {} signed_out ({}/{} fresh usage)",
                acc.ready, acc.limited, acc.held, acc.signed_out, acc.fresh_usage, acc.total
            ));
        }
        if let Some(leases) = report.vapord.active_leases {
            parts.push(format!("leases: {leases}"));
        }
        if let Some(ref tasks) = report.vapord.tasks {
            parts.push(format!("tasks: {}/{} active", tasks.active, tasks.total));
        }
        if report.vapord.plugins.is_empty() {
            parts.push("plugins: none".to_string());
        } else {
            let names: Vec<String> = report
                .vapord
                .plugins
                .iter()
                .map(|p| format!("{}({})", p.name, p.mode))
                .collect();
            parts.push(format!("plugins: {}", names.join(", ")));
        }
        if let Some(ref err) = report.vapord.error {
            parts.push(format!("note: {err}"));
        }
        parts.join(" · ")
    } else {
        format!(
            "unreachable ({}) — {}",
            report.vapord.url,
            report
                .vapord
                .error
                .as_deref()
                .unwrap_or("health check failed")
        )
    };
    out.push_str(&format!(
        "  {} {:<14} {vapord_detail}\n",
        report.vapord.status.marker(),
        "vapord"
    ));

    // rex
    let rex_detail = match (&report.rex.binary, report.rex.live_sessions) {
        (Some(bin), Some(sessions)) => {
            let env_tag = if report.rex.inside_rex {
                "inside rex"
            } else {
                "standalone"
            };
            format!("{sessions} live session(s) · {env_tag} · {bin}")
        }
        (Some(bin), None) => format!(
            "{} · {bin}",
            report.rex.error.as_deref().unwrap_or("server not running")
        ),
        (None, _) => report
            .rex
            .error
            .as_deref()
            .unwrap_or("not found")
            .to_string(),
    };
    out.push_str(&format!(
        "  {} {:<14} {rex_detail}\n",
        report.rex.status.marker(),
        "rex"
    ));

    // vapor-browser
    let browser_detail = if report.vapor_browser.ok {
        let ver = report.vapor_browser.version.as_deref().unwrap_or("unknown");
        let tabs = report
            .vapor_browser
            .open_tabs
            .map(|n| format!("{n} open tab(s)"))
            .unwrap_or_else(|| {
                report
                    .vapor_browser
                    .error
                    .as_deref()
                    .map(|e| format!("tabs unavailable ({e})"))
                    .unwrap_or_else(|| "tabs unavailable".to_string())
            });
        format!("v{ver} · {} · {tabs}", report.vapor_browser.url)
    } else {
        format!(
            "absent/unreachable ({}) — {}",
            report.vapor_browser.url,
            report
                .vapor_browser
                .error
                .as_deref()
                .unwrap_or("not running")
        )
    };
    out.push_str(&format!(
        "  {} {:<14} {browser_detail}\n",
        report.vapor_browser.status.marker(),
        "vapor-browser"
    ));

    // vapor-mac
    let mac_state = match (report.vapor_mac.app_installed, report.vapor_mac.running) {
        (true, true) => "running",
        (true, false) => "installed, not running",
        (false, true) => "running (app bundle not in standard path)",
        (false, false) => "not installed",
    };
    let mut mac_parts = vec![mac_state.to_string()];
    if let Some(ref path) = report.vapor_mac.app_path {
        mac_parts.push(path.clone());
    }
    if let Some(ref ts) = report.vapor_mac.state_timestamp {
        mac_parts.push(format!("state: {ts}"));
    }
    if !report.vapor_mac.recent_issues.is_empty() {
        mac_parts.push(format!(
            "{} recent warn/err log line(s)",
            report.vapor_mac.recent_issues.len()
        ));
    }
    out.push_str(&format!(
        "  {} {:<14} {}\n",
        report.vapor_mac.status.marker(),
        "vapor-mac",
        mac_parts.join(" · ")
    ));

    if !report.vapor_mac.recent_issues.is_empty() {
        out.push_str("\nRecent log warnings/errors:\n");
        for issue in &report.vapor_mac.recent_issues {
            out.push_str(&format!(
                "  [{}] {}: {}\n",
                issue.source, issue.level, issue.line
            ));
        }
    }

    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use vapor_proto::{
        AccountId, AccountRecord, HostId, Lease, LeaseToken, ModelTier, ProviderKind, SessionId,
        UsageSnapshot,
    };

    fn sample_account(
        id: &str,
        readiness: AccountReadiness,
        observed_at_secs: Option<u64>,
    ) -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: id.to_string(),
            provider: ProviderKind::Claude,
            host_id: None,
            pinned_host: None,
            config_dir: None,
            readiness,
            usage: observed_at_secs.map(|ts| UsageSnapshot {
                observed_at_secs: ts,
                ..UsageSnapshot::default()
            }),
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        }
    }

    #[test]
    fn summarizes_snapshot_counts_fresh_usage_and_active_leases() {
        let now = 10_000;
        let snap = PoolSnapshot {
            generated_at_secs: now,
            accounts: vec![
                sample_account("a1", AccountReadiness::Ready, Some(now - 60)),
                sample_account(
                    "a2",
                    AccountReadiness::Limited {
                        resets_at_secs: Some(now + 3600),
                        reason: "5h".to_string(),
                    },
                    Some(now - 5000), // stale (> 900s)
                ),
                sample_account(
                    "a3",
                    AccountReadiness::Held {
                        reason: "manual".to_string(),
                    },
                    Some(now - 10),
                ),
                sample_account("a4", AccountReadiness::SignedOut, None),
            ],
            leases: vec![
                Lease {
                    token: LeaseToken(1),
                    session_id: SessionId("s1".to_string()),
                    host_id: HostId("h1".to_string()),
                    account_id: AccountId("a1".to_string()),
                    provider: ProviderKind::Claude,
                    tier: ModelTier::Frontier,
                    acquired_at_secs: now - 30,
                    expires_at_secs: now + 300,
                },
                Lease {
                    token: LeaseToken(2),
                    session_id: SessionId("s2".to_string()),
                    host_id: HostId("h1".to_string()),
                    account_id: AccountId("a1".to_string()),
                    provider: ProviderKind::Claude,
                    tier: ModelTier::Frontier,
                    acquired_at_secs: now - 500,
                    expires_at_secs: now - 10, // expired
                },
            ],
            metadata: BTreeMap::new(),
        };

        let (counts, active_leases) = summarize_snapshot(&snap, now, USAGE_FRESH_SECS);
        assert_eq!(counts.total, 4);
        assert_eq!(counts.ready, 1);
        assert_eq!(counts.limited, 1);
        assert_eq!(counts.held, 1);
        assert_eq!(counts.signed_out, 1);
        assert_eq!(counts.fresh_usage, 2);
        assert_eq!(active_leases, 1);
    }

    #[test]
    fn summarizes_active_vs_total_tasks() {
        let mk = |id: &str, state: TaskState| TaskRecord {
            id: id.to_string(),
            prompt: "p".to_string(),
            title: "t".to_string(),
            provider: ProviderKind::Claude,
            cwd: "/tmp".to_string(),
            project: "vapor".to_string(),
            rex_session: "s".to_string(),
            rex_window: None,
            rex_block: None,
            account_id: None,
            session_id: None,
            pid: None,
            state,
            headline: String::new(),
            created_at_secs: 1,
            updated_at_secs: 1,
            host_id: None,
            tier: None,
            model: None,
            attention: None,
            origin: vapor_proto::TaskOrigin::Dispatch,
            title_pinned: false,
            facets: std::collections::BTreeMap::new(),
        };
        let tasks = vec![
            mk("1", TaskState::Launching),
            mk("2", TaskState::Working),
            mk("3", TaskState::Waiting),
            mk("4", TaskState::Idle),
            mk("5", TaskState::Exited),
            mk("6", TaskState::Failed),
        ];
        let summary = summarize_tasks(&tasks);
        assert_eq!(
            summary,
            TaskCounts {
                active: 4,
                total: 6
            }
        );
    }

    #[test]
    fn parses_rex_sessions_and_browser_list_tabs() {
        assert_eq!(parse_rex_session_count("").unwrap(), 0);
        assert_eq!(parse_rex_session_count("[]").unwrap(), 0);
        assert_eq!(
            parse_rex_session_count(r#"[{"id":"s1"},{"id":"s2"}]"#).unwrap(),
            2
        );
        assert_eq!(
            parse_rex_session_count(r#"{"sessions":[{"session_id":"s1"}]}"#).unwrap(),
            1
        );

        assert_eq!(
            parse_browser_list_tabs(br#"{"ok":true,"data":[{"tabId":"t1"},{"tabId":"t2"}]}"#)
                .unwrap(),
            2
        );
        assert_eq!(parse_browser_list_tabs(br#"[{"tabId":"t1"}]"#).unwrap(), 1);
        assert_eq!(
            parse_browser_list_tabs(br#"{"tabs":[{"tabId":"t1"}]}"#).unwrap(),
            1
        );
        assert!(parse_browser_list_tabs(br#"{"ok":false,"error":"boom"}"#).is_err());
    }

    #[test]
    fn parses_health_plugins_and_state_timestamp() {
        let h = parse_health_response(br#"{"status":"ok","version":"0.2.0"}"#).unwrap();
        assert_eq!(h.status, "ok");
        assert_eq!(h.version, "0.2.0");

        let wrapped = br#"{"plugins":[{"name":"tokscale","mode":"hook","events":[],"capabilities":[],"command":[],"manifest_path":"/tmp/p.toml","enabled":true}]}"#;
        let plugins = parse_plugins_json(wrapped).unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "tokscale");
        assert_eq!(plugins[0].mode, "hook");

        assert_eq!(
            extract_state_timestamp(r#"{"updatedAt":"2026-12-04T18:41:00Z","accounts":3}"#)
                .as_deref(),
            Some("2026-12-04T18:41:00Z")
        );
        assert_eq!(
            extract_state_timestamp(r#"{"timestamp":1764873660}"#).as_deref(),
            Some("1764873660")
        );
        assert_eq!(extract_state_timestamp(r#"{"other":true}"#), None);
    }

    #[test]
    fn tails_recent_jsonl_and_plain_log_issues() {
        let jsonl = "\
{\"ts\":\"10:00:01\",\"level\":\"info\",\"message\":\"booted\"}\n\
{\"ts\":\"10:00:02\",\"level\":\"warn\",\"message\":\"slow probe\"}\n\
{\"ts\":\"10:00:03\",\"level\":\"error\",\"message\":\"socket closed\"}\n\
not-json WARN fallback warning\n";

        let json_issues = tail_jsonl_issues(jsonl, "vapor-mac.jsonl", 2);
        assert_eq!(json_issues.len(), 2);
        assert_eq!(json_issues[0].level, "error");
        assert_eq!(json_issues[0].line, "10:00:03 socket closed");
        assert_eq!(json_issues[1].level, "warn");
        assert_eq!(json_issues[1].line, "not-json WARN fallback warning");

        let plain = "\
vapord 0.1.0 listening on http://127.0.0.1:7845\n\
WARN probe retry for claude:work\n\
ERROR failed to persist pool.json\n\
vapord shutting down...\n";
        let plain_issues = tail_plain_log_issues(plain, "vapord.log", 10);
        assert_eq!(plain_issues.len(), 2);
        assert_eq!(plain_issues[0].level, "warn");
        assert_eq!(plain_issues[1].level, "error");
    }

    #[test]
    fn formats_doctor_report_with_markers_and_serializes_json() {
        let report = DoctorReport {
            checked_at_secs: 1_764_873_660,
            overall: CheckStatus::Warn,
            vapord: VapordReport {
                url: "http://127.0.0.1:7845".to_string(),
                status: CheckStatus::Ok,
                ok: true,
                version: Some("0.1.0".to_string()),
                accounts: Some(AccountCounts {
                    total: 3,
                    ready: 2,
                    limited: 1,
                    held: 0,
                    signed_out: 0,
                    fresh_usage: 2,
                }),
                active_leases: Some(1),
                tasks: Some(TaskCounts {
                    active: 1,
                    total: 4,
                }),
                plugins: vec![LoadedPlugin {
                    name: "claude-reset".to_string(),
                    mode: "hook".to_string(),
                    enabled: true,
                }],
                error: None,
            },
            rex: RexReport {
                status: CheckStatus::Ok,
                binary: Some("/usr/local/bin/rex".to_string()),
                inside_rex: true,
                live_sessions: Some(3),
                error: None,
            },
            vapor_browser: VaporBrowserReport {
                url: "http://127.0.0.1:7846".to_string(),
                status: CheckStatus::Warn,
                ok: false,
                version: None,
                open_tabs: None,
                error: Some("connection refused".to_string()),
            },
            vapor_mac: VaporMacReport {
                status: CheckStatus::Ok,
                app_installed: true,
                app_path: Some("/Applications/Vapor.app".to_string()),
                running: true,
                state_path: "/Users/dev/Library/Logs/vapor-mac-state.json".to_string(),
                state_timestamp: Some("2026-12-04T18:41:00Z".to_string()),
                recent_issues: vec![LogIssue {
                    source: "vapord.log".to_string(),
                    level: "warn".to_string(),
                    line: "WARN slow probe".to_string(),
                }],
            },
        };

        let rendered = format_doctor_report(&report);
        assert!(rendered.contains("Vapor Doctor (⚠)"));
        assert!(rendered.contains("✓ vapord"));
        assert!(rendered.contains("2 ready / 1 limited / 0 held / 0 signed_out (2/3 fresh usage)"));
        assert!(rendered.contains("tasks: 1/4 active"));
        assert!(rendered.contains("claude-reset(hook)"));
        assert!(rendered.contains("✓ rex"));
        assert!(rendered.contains("3 live session(s)"));
        assert!(rendered.contains("⚠ vapor-browser"));
        assert!(rendered.contains("✓ vapor-mac"));
        assert!(rendered.contains("[vapord.log] warn: WARN slow probe"));

        let json = serde_json::to_string_pretty(&report).unwrap();
        let parsed: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["overall"], "warn");
        assert_eq!(parsed["vapord"]["accounts"]["ready"], 2);
        assert_eq!(parsed["rex"]["live_sessions"], 3);
        assert_eq!(parsed["vapor_browser"]["ok"], false);
        assert_eq!(parsed["vapor_mac"]["running"], true);
    }
}
