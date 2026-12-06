//! Native Codex `app-server` stdio JSON-RPC usage prober and idempotent earned-reset claimer.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vapor_proto::{BasisPoints, ClaimResetStatus, QuotaWindow, UsageSnapshot};

/// CLI `-c` pins passed to `codex` so `app-server` talks directly to ChatGPT's
/// OpenAI subscription backend with file-backed credentials.
pub const CODEX_PROFILE_PINS: [&str; 8] = [
    "-c",
    "model_provider=\"openai\"",
    "-c",
    "forced_login_method=\"chatgpt\"",
    "-c",
    "chatgpt_base_url=\"https://chatgpt.com/backend-api/\"",
    "-c",
    "cli_auth_credentials_store=\"file\"",
];

const DEFAULT_FIVE_HOUR_SECS: u64 = 18_000;
const DEFAULT_WEEKLY_SECS: u64 = 604_800;
const STALE_LOCK_AGE: Duration = Duration::from_secs(120);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const MAX_LOCK_WAIT: Duration = Duration::from_secs(5);

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(0);

/// An available Codex earned-reset credit returned by `account/rateLimits/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexResetCredit {
    pub credit_id: String,
    pub expires_at_secs: Option<u64>,
}

/// Parsed quota and earned-reset credit reading from Codex `account/rateLimits/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexRateLimitsReading {
    pub account_id: Option<String>,
    pub email: Option<String>,
    /// Confirmed native login at both ends of this read. Never serialized.
    #[serde(skip)]
    pub verified_chatgpt: bool,
    #[serde(default)]
    pub plan: Option<String>,
    pub ordinary_usage_allowed: bool,
    pub rate_limit_reached: bool,
    pub usage: UsageSnapshot,
    pub available_credits: Vec<CodexResetCredit>,
}

/// Result of an idempotent native Codex earned-reset claim attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexClaimOutcome {
    pub status: ClaimResetStatus,
    pub reason: Option<String>,
    pub updated_usage: Option<UsageSnapshot>,
    pub idempotency_key: Option<String>,
}

/// Parses the JSON `result` object from Codex `account/rateLimits/read`.
pub fn parse_rate_limits_response(
    val: &Value,
    observed_at_secs: u64,
) -> Result<CodexRateLimitsReading, String> {
    if !val.is_object() {
        return Err("rate limits response must be a JSON object".to_string());
    }

    let account_id = non_empty_str(val.get("accountId"))
        .or_else(|| non_empty_str(val.get("account_id")))
        .map(str::to_string);
    let email = non_empty_str(val.get("email")).map(str::to_string);

    let bucket = val
        .get("rateLimitsByLimitId")
        .and_then(|m| m.get("codex"))
        .filter(|v| v.is_object())
        .or_else(|| val.get("rateLimits").filter(|v| v.is_object()));

    let rate_limit_reached = val
        .get("rateLimitReachedType")
        .or_else(|| bucket.and_then(|b| b.get("rateLimitReachedType")))
        .and_then(Value::as_str)
        .is_some_and(|s| s == "rate_limit_reached");

    let ordinary_usage_allowed = val
        .get("ordinaryUsageAllowed")
        .and_then(Value::as_bool)
        .or_else(|| {
            bucket
                .and_then(|b| b.get("allowed"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(!rate_limit_reached);

    let (five_hour, weekly) = bucket.map(parse_quota_pair).unwrap_or_default();

    let available_credits = parse_available_credits(val, observed_at_secs);
    let earned_reset_available =
        !available_credits.is_empty() && (!ordinary_usage_allowed || rate_limit_reached);

    let groups = val
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|map| map.iter())
        .filter(|(id, _)| id.as_str() != "codex")
        .filter_map(|(id, b)| {
            let (primary, secondary) = parse_quota_pair(b);
            if primary.is_none() && secondary.is_none() {
                return None;
            }
            Some(vapor_proto::QuotaGroup {
                name: id.clone(),
                models: Vec::new(),
                five_hour: primary,
                weekly: secondary,
            })
        })
        .collect();
    let usage = UsageSnapshot {
        observed_at_secs,
        five_hour,
        weekly,
        groups,
        earned_reset_available,
    };

    Ok(CodexRateLimitsReading {
        verified_chatgpt: false,
        account_id,
        email,
        plan: bucket
            .and_then(|b| non_empty_str(b.get("planType")))
            .map(str::to_owned),
        ordinary_usage_allowed,
        rate_limit_reached,
        usage,
        available_credits,
    })
}

fn parse_quota_pair(bucket: &Value) -> (Option<QuotaWindow>, Option<QuotaWindow>) {
    let primary = bucket
        .get("primary")
        .and_then(|w| parse_quota_window(w, DEFAULT_FIVE_HOUR_SECS));
    let secondary = bucket
        .get("secondary")
        .and_then(|w| parse_quota_window(w, DEFAULT_WEEKLY_SECS));
    if secondary.is_none()
        && primary
            .as_ref()
            .is_some_and(|w| w.window_secs == DEFAULT_WEEKLY_SECS)
    {
        (None, primary)
    } else {
        (primary, secondary)
    }
}

fn parse_quota_window(val: &Value, default_window_secs: u64) -> Option<QuotaWindow> {
    let obj = val.as_object()?;
    let used_pct = obj.get("usedPercent").and_then(Value::as_f64)?;
    let used = percent_to_basis_points(used_pct);
    let resets_at_secs = obj.get("resetsAt").and_then(value_to_u64);
    let window_secs = obj
        .get("windowDurationMins")
        .and_then(value_to_u64)
        .filter(|&mins| mins > 0)
        .map(|mins| mins.saturating_mul(60))
        .unwrap_or(default_window_secs);

    Some(QuotaWindow {
        used,
        resets_at_secs,
        window_secs,
    })
}

fn percent_to_basis_points(pct: f64) -> BasisPoints {
    if !pct.is_finite() || pct <= 0.0 {
        return BasisPoints::ZERO;
    }
    let clamped = pct.clamp(0.0, 100.0);
    let bps = (clamped * 100.0).round() as u16;
    BasisPoints(bps.min(BasisPoints::FULL.0))
}

fn parse_available_credits(val: &Value, observed_at_secs: u64) -> Vec<CodexResetCredit> {
    let Some(credits_obj) = val.get("rateLimitResetCredits").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(credits_arr) = credits_obj.get("credits").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut credits = Vec::new();
    for entry in credits_arr {
        let status = entry.get("status").and_then(Value::as_str);
        let reset_type = entry.get("resetType").and_then(Value::as_str);
        if status != Some("available") || reset_type != Some("codexRateLimits") {
            continue;
        }

        let Some(credit_id) = non_empty_str(entry.get("creditId"))
            .or_else(|| non_empty_str(entry.get("id")))
            .map(str::to_string)
        else {
            continue;
        };

        let expires_at_secs = entry.get("expiresAt").and_then(value_to_u64);
        if let Some(exp) = expires_at_secs
            && exp <= observed_at_secs
        {
            continue;
        }

        credits.push(CodexResetCredit {
            credit_id,
            expires_at_secs,
        });
    }

    credits.sort_by(|a, b| match (a.expires_at_secs, b.expires_at_secs) {
        (Some(ea), Some(eb)) => ea.cmp(&eb).then_with(|| a.credit_id.cmp(&b.credit_id)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.credit_id.cmp(&b.credit_id),
    });

    credits
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn value_to_u64(val: &Value) -> Option<u64> {
    if let Some(u) = val.as_u64() {
        return Some(u);
    }
    if let Some(i) = val.as_i64() {
        return u64::try_from(i).ok();
    }
    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f >= 0.0
        && f <= u64::MAX as f64
    {
        return Some(f as u64);
    }
    None
}

/// Probes Codex account quota and available earned-reset credits synchronously
/// via `codex app-server --listen stdio://`.
pub fn probe_codex_usage_sync(
    codex_bin: &str,
    config_dir: Option<&Path>,
    observed_at_secs: u64,
    timeout: Duration,
) -> Result<CodexRateLimitsReading, String> {
    let deadline = Instant::now() + timeout;
    read_usage(
        AppServerClient::spawn(codex_bin, config_dir, deadline, None)?,
        observed_at_secs,
        deadline,
    )
}

/// Qualifies a wrapped child's actual native configuration, including project-local options.
/// This call is read-only and never redeems credits.
pub fn probe_codex_child_usage(
    bin: &str,
    profile: &Path,
    cwd: &Path,
    now: u64,
) -> Result<CodexRateLimitsReading, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    read_usage(
        AppServerClient::spawn(bin, Some(profile), deadline, Some(cwd))?,
        now,
        deadline,
    )
}

fn read_usage(
    mut client: AppServerClient,
    observed_at_secs: u64,
    deadline: Instant,
) -> Result<CodexRateLimitsReading, String> {
    let before_val = client.call("account/read", json!({ "refreshToken": false }), deadline)?;
    let before = parse_account_identity(&before_val);
    verify_chatgpt_account(&before)?;

    let limits_val = client.call("account/rateLimits/read", json!({}), deadline)?;
    let mut reading = parse_rate_limits_response(&limits_val, observed_at_secs)?;

    let after_val = client.call("account/read", json!({ "refreshToken": false }), deadline)?;
    let after = parse_account_identity(&after_val);
    verify_chatgpt_account(&after)?;
    verify_account_stable(&before, &after)?;

    if before
        .account_id
        .as_ref()
        .zip(reading.account_id.as_ref())
        .is_some_and(|(a, b)| a != b)
        || before
            .email
            .as_ref()
            .zip(reading.email.as_ref())
            .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b))
    {
        return Err("Codex quota subject differs from signed-in account".into());
    }
    let before_plan = before_val
        .pointer("/account/planType")
        .and_then(Value::as_str);
    let after_plan = after_val
        .pointer("/account/planType")
        .and_then(Value::as_str);
    reading.verified_chatgpt = before.account_type.as_deref() == Some("chatgpt")
        && after.account_type.as_deref() == Some("chatgpt")
        && before_plan == after_plan
        && !before_plan
            .zip(reading.plan.as_deref())
            .is_some_and(|(a, b)| a != b);
    if reading.plan.is_none() {
        reading.plan = before_val
            .pointer("/account/planType")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }
    if reading.account_id.is_none() {
        reading.account_id = before.account_id;
    }
    if reading.email.is_none() {
        reading.email = before.email;
    }

    Ok(reading)
}

pub struct OnboardingLogin {
    pub email: String,
    pub plan: Option<String>,
    pub identity: Option<String>,
}

/// Read the effective login without opening its credential store. When an external
/// manager is present, derive its comparison key from the same native method sequence.
/// A missing rate limit or changed account can never establish an alias.
pub fn onboarding_login(
    bin: &str,
    profile: &Path,
    compare: bool,
    timeout: Duration,
) -> Option<OnboardingLogin> {
    let deadline = Instant::now() + timeout;
    // Respect the profile's credential-store setting and provider configuration.
    let mut client = AppServerClient::spawn(bin, Some(profile), deadline, Some(profile)).ok()?;
    let get = |client: &mut AppServerClient| {
        client.call("account/read", json!({"refreshToken":false}), deadline)
    };
    let first = get(&mut client).ok()?;
    let a = first.get("account")?;
    if a.get("type")?.as_str()? != "chatgpt" {
        return None;
    }
    let email = a.get("email")?.as_str()?.trim();
    if email.len() > 254
        || !email.contains('@')
        || email.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let key = if compare {
        let revision = client.auth_revision;
        let limits = client
            .call("account/rateLimits/read", json!({}), deadline)
            .ok();
        let last = get(&mut client).ok()?;
        if last.get("account") != Some(a) {
            return None;
        }
        if let (Some(id), Some(meter)) = (
            a.get("accountId").and_then(Value::as_str),
            limits
                .as_ref()
                .and_then(|v| v.get("accountId"))
                .and_then(Value::as_str),
        ) && id != meter
        {
            return None;
        }
        // Native startup can announce an account update between two identical
        // reads. The second read confirms the displayed subject. Only a quiet
        // interval can bind that subject to the payer from the intervening meter.
        limits
            .as_ref()
            .filter(|_| revision == client.auth_revision)
            .and_then(|limits| {
                let account_id = limits.get("accountId")?.as_str()?;
                if account_id.is_empty() || account_id.len() > 512 {
                    return None;
                }
                Some(onboarding_key(
                    account_id,
                    email,
                    a.get("workspaceName").and_then(Value::as_str),
                ))
            })
    } else {
        None
    };
    let plan = a
        .get("planType")
        .and_then(Value::as_str)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 60
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_. ".contains(&b))
        })
        .map(str::to_owned);
    Some(OnboardingLogin {
        email: email.to_owned(),
        plan,
        identity: key,
    })
}

fn onboarding_key(account_id: &str, email: &str, workspace: Option<&str>) -> String {
    let signature = json!(["chatgpt", email.to_lowercase(), workspace]).to_string();
    let wire = json!([account_id, signature]).to_string();
    format!("{:x}", Sha256::digest(wire.as_bytes()))
}

/// Claims an earned reset credit for a rate-limited Codex account using an
/// exclusive lock file and durable pre-consume idempotency journal.
pub fn claim_codex_reset_sync(
    codex_bin: &str,
    config_dir: Option<&Path>,
    account_id: &str,
    journal_path: &Path,
    observed_at_secs: u64,
    timeout: Duration,
) -> Result<CodexClaimOutcome, String> {
    let deadline = Instant::now() + timeout;
    let _lock = JournalLockGuard::acquire(journal_path, deadline)?;
    let mut journal = ResetJournal::load(journal_path)?;

    let mut client = AppServerClient::spawn(codex_bin, config_dir, deadline, None)?;

    let account_val = client.call("account/read", json!({ "refreshToken": false }), deadline)?;
    let identity = parse_account_identity(&account_val);
    verify_chatgpt_account(&identity)?;

    let limits_val = client.call("account/rateLimits/read", json!({}), deadline)?;
    let reading = parse_rate_limits_response(&limits_val, observed_at_secs)?;

    if reading.ordinary_usage_allowed && !reading.rate_limit_reached {
        return Ok(CodexClaimOutcome {
            status: ClaimResetStatus::NotClaimed,
            reason: Some("quota window already open".to_string()),
            updated_usage: Some(reading.usage),
            idempotency_key: None,
        });
    }

    let Some(credit) = reading.available_credits.first() else {
        return Ok(CodexClaimOutcome {
            status: ClaimResetStatus::NotOffered,
            reason: Some("no reset credit available".to_string()),
            updated_usage: Some(reading.usage),
            idempotency_key: None,
        });
    };

    let credit_id = credit.credit_id.clone();
    let idempotency_key = journal.upsert_pending(account_id, &credit_id, observed_at_secs);
    journal.save_atomic(journal_path)?;

    let consume_val = client.call(
        "account/rateLimitResetCredit/consume",
        json!({
            "idempotencyKey": idempotency_key,
            "creditId": credit_id,
        }),
        deadline,
    )?;

    let outcome_str = consume_val
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("");

    match outcome_str {
        "noCredit" => {
            journal.mark_outcome(
                account_id,
                &credit_id,
                &idempotency_key,
                "not_offered",
                Some(outcome_str),
                observed_at_secs,
            );
            journal.save_atomic(journal_path)?;
            Ok(CodexClaimOutcome {
                status: ClaimResetStatus::NotOffered,
                reason: Some("no reset credit available".to_string()),
                updated_usage: Some(reading.usage),
                idempotency_key: Some(idempotency_key),
            })
        }
        "nothingToReset" => {
            journal.mark_outcome(
                account_id,
                &credit_id,
                &idempotency_key,
                "not_claimed",
                Some(outcome_str),
                observed_at_secs,
            );
            journal.save_atomic(journal_path)?;
            Ok(CodexClaimOutcome {
                status: ClaimResetStatus::NotClaimed,
                reason: Some("nothing to reset".to_string()),
                updated_usage: Some(reading.usage),
                idempotency_key: Some(idempotency_key),
            })
        }
        "reset" | "alreadyRedeemed" => {
            let verify_val = client.call("account/rateLimits/read", json!({}), deadline)?;
            let verified = parse_rate_limits_response(&verify_val, observed_at_secs)?;

            if verified.ordinary_usage_allowed {
                journal.mark_outcome(
                    account_id,
                    &credit_id,
                    &idempotency_key,
                    "restored",
                    Some(outcome_str),
                    observed_at_secs,
                );
                journal.save_atomic(journal_path)?;
                Ok(CodexClaimOutcome {
                    status: ClaimResetStatus::Restored,
                    reason: Some(format!("reset confirmed ({outcome_str})")),
                    updated_usage: Some(verified.usage),
                    idempotency_key: Some(idempotency_key),
                })
            } else {
                journal.mark_outcome(
                    account_id,
                    &credit_id,
                    &idempotency_key,
                    "not_claimed",
                    Some(outcome_str),
                    observed_at_secs,
                );
                journal.save_atomic(journal_path)?;
                Ok(CodexClaimOutcome {
                    status: ClaimResetStatus::NotClaimed,
                    reason: Some(format!(
                        "consume returned `{outcome_str}` but ordinary usage is still disallowed"
                    )),
                    updated_usage: Some(verified.usage),
                    idempotency_key: Some(idempotency_key),
                })
            }
        }
        other => {
            journal.mark_outcome(
                account_id,
                &credit_id,
                &idempotency_key,
                "not_claimed",
                if other.is_empty() { None } else { Some(other) },
                observed_at_secs,
            );
            journal.save_atomic(journal_path)?;
            Ok(CodexClaimOutcome {
                status: ClaimResetStatus::NotClaimed,
                reason: Some(format!("unexpected consume outcome `{other}`")),
                updated_usage: Some(reading.usage),
                idempotency_key: Some(idempotency_key),
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountIdentity {
    account_type: Option<String>,
    account_id: Option<String>,
    email: Option<String>,
}

fn parse_account_identity(val: &Value) -> AccountIdentity {
    let target = val.get("account").filter(|v| v.is_object()).unwrap_or(val);

    let account_type = non_empty_str(target.get("type")).map(str::to_string);
    let account_id = non_empty_str(target.get("accountId"))
        .or_else(|| non_empty_str(target.get("account_id")))
        .or_else(|| non_empty_str(target.get("id")))
        .map(str::to_string);
    let email = non_empty_str(target.get("email")).map(str::to_string);

    AccountIdentity {
        account_type,
        account_id,
        email,
    }
}

fn verify_chatgpt_account(identity: &AccountIdentity) -> Result<(), String> {
    if let Some(ref account_type) = identity.account_type
        && account_type != "chatgpt"
    {
        return Err(format!(
            "unsupported Codex account type `{account_type}` (expected `chatgpt`)"
        ));
    }
    Ok(())
}

fn verify_account_stable(before: &AccountIdentity, after: &AccountIdentity) -> Result<(), String> {
    if before.account_id != after.account_id || before.email != after.email {
        return Err("Codex account identity changed mid-read".into());
    }
    Ok(())
}

struct AppServerClient {
    child: Child,
    stdin: Option<ChildStdin>,
    lines_rx: Receiver<io::Result<Option<String>>>,
    next_id: u64,
    auth_revision: u64,
}

impl AppServerClient {
    fn spawn(
        codex_bin: &str,
        config_dir: Option<&Path>,
        deadline: Instant,
        child_cwd: Option<&Path>,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(codex_bin);
        if let Some(cwd) = child_cwd {
            cmd.current_dir(cwd);
        } else {
            cmd.args(CODEX_PROFILE_PINS);
        }
        cmd.args(["app-server", "--listen", "stdio://"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        if let Some(dir) = config_dir {
            cmd.env("CODEX_HOME", dir);
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("failed to spawn `{codex_bin}` app-server: {err}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open codex app-server stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to open codex app-server stdout".to_string())?;

        let (tx, rx) = mpsc::sync_channel(8);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                const MAX_FRAME_BYTES: u64 = 1024 * 1024;
                match std::io::Read::take(&mut reader, MAX_FRAME_BYTES + 1).read_line(&mut line) {
                    Ok(n) if n as u64 > MAX_FRAME_BYTES => {
                        let _ = tx.send(Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Oversized Codex RPC frame",
                        )));
                        break;
                    }
                    Ok(0) => {
                        let _ = tx.send(Ok(None));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(Some(line))).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        break;
                    }
                }
            }
        });

        let mut client = Self {
            child,
            stdin: Some(stdin),
            lines_rx: rx,
            next_id: 1,
            auth_revision: 0,
        };
        // App-server rejects account methods until each connection completes
        // the handshake. Share the caller's deadline with the usage/reset work.
        client.call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "vapor",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
            deadline,
        )?;
        client.send_message(
            "initialized",
            json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
        )?;
        Ok(client)
    }

    fn call(&mut self, method: &str, params: Value, deadline: Instant) -> Result<Value, String> {
        let req_id = self.next_id;
        self.next_id += 1;

        let request = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        });
        self.send_message(method, request)?;

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out waiting for JSON-RPC `{method}` response"
                ));
            }

            let line = match self.lines_rx.recv_timeout(remaining) {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "codex app-server closed stdout before answering `{method}`"
                    ));
                }
                Ok(Err(err)) => {
                    return Err(format!(
                        "failed reading codex app-server stdout for `{method}`: {err}"
                    ));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out waiting for JSON-RPC `{method}` response"
                    ));
                }
            };

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            if msg.get("method").and_then(Value::as_str) == Some("account/updated") {
                self.auth_revision += 1;
            }
            let Some(msg_id) = msg.get("id") else {
                // JSON-RPC notification (no id): skip.
                continue;
            };
            if msg_id.is_null() {
                continue;
            }

            let matches_id = msg_id.as_u64() == Some(req_id)
                || msg_id.as_str().and_then(|s| s.parse::<u64>().ok()) == Some(req_id);
            if !matches_id {
                continue;
            }

            if let Some(err_val) = msg.get("error").filter(|v| !v.is_null()) {
                let code = err_val
                    .get("code")
                    .and_then(Value::as_i64)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                let message = err_val
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown JSON-RPC error");
                return Err(format!(
                    "codex app-server `{method}` failed (code {code}): {message}"
                ));
            }

            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    fn send_message(&mut self, method: &str, message: Value) -> Result<(), String> {
        let encoded = serde_json::to_string(&message)
            .map_err(|err| format!("failed to encode JSON-RPC message `{method}`: {err}"))?;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "codex app-server stdin closed".to_string())?;
        writeln!(stdin, "{encoded}")
            .and_then(|()| stdin.flush())
            .map_err(|err| format!("failed to write JSON-RPC message `{method}`: {err}"))
    }
}

impl Drop for AppServerClient {
    fn drop(&mut self) {
        self.stdin.take();
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

struct JournalLockGuard {
    lock_path: PathBuf,
}

impl JournalLockGuard {
    fn acquire(journal_path: &Path, deadline: Instant) -> Result<Self, String> {
        if let Some(parent) = journal_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create journal directory `{}`: {err}",
                    parent.display()
                )
            })?;
        }

        let lock_path = lock_path_for(journal_path);
        let wait_until = deadline.min(Instant::now() + MAX_LOCK_WAIT);

        loop {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut file) => {
                    let now_secs = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let _ = writeln!(file, "pid={} ts={}", std::process::id(), now_secs);
                    let _ = file.sync_all();
                    return Ok(Self { lock_path });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if is_stale_lock(&lock_path) {
                        let _ = fs::remove_file(&lock_path);
                        continue;
                    }
                    let remaining = wait_until.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(format!(
                            "timed out acquiring codex reset journal lock `{}`",
                            lock_path.display()
                        ));
                    }
                    thread::sleep(LOCK_RETRY_INTERVAL.min(remaining));
                }
                Err(err) => {
                    return Err(format!(
                        "failed to acquire codex reset journal lock `{}`: {err}",
                        lock_path.display()
                    ));
                }
            }
        }
    }
}

impl Drop for JournalLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn lock_path_for(journal_path: &Path) -> PathBuf {
    let mut os = journal_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn is_stale_lock(lock_path: &Path) -> bool {
    let Ok(meta) = fs::metadata(lock_path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age > STALE_LOCK_AGE,
        Err(_) => false,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ResetJournal {
    #[serde(default)]
    entries: Vec<ResetJournalEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResetJournalEntry {
    account_id: String,
    credit_id: String,
    idempotency_key: String,
    status: String,
    created_at_secs: u64,
    updated_at_secs: u64,
    #[serde(default)]
    outcome: Option<String>,
}

impl ResetJournal {
    fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(Self::default());
                }
                serde_json::from_str(&raw).map_err(|err| {
                    format!(
                        "failed to parse codex reset journal `{}`: {err}",
                        path.display()
                    )
                })
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!(
                "failed to read codex reset journal `{}`: {err}",
                path.display()
            )),
        }
    }

    fn upsert_pending(
        &mut self,
        account_id: &str,
        credit_id: &str,
        observed_at_secs: u64,
    ) -> String {
        if let Some(existing) = self.entries.iter_mut().find(|e| {
            e.account_id == account_id && e.credit_id == credit_id && e.status == "pending"
        }) {
            existing.updated_at_secs = observed_at_secs;
            return existing.idempotency_key.clone();
        }

        let key = generate_idempotency_key(account_id, credit_id, observed_at_secs);
        self.entries.push(ResetJournalEntry {
            account_id: account_id.to_string(),
            credit_id: credit_id.to_string(),
            idempotency_key: key.clone(),
            status: "pending".to_string(),
            created_at_secs: observed_at_secs,
            updated_at_secs: observed_at_secs,
            outcome: None,
        });
        key
    }

    fn mark_outcome(
        &mut self,
        account_id: &str,
        credit_id: &str,
        idempotency_key: &str,
        status: &str,
        outcome: Option<&str>,
        observed_at_secs: u64,
    ) {
        if let Some(entry) = self.entries.iter_mut().rev().find(|e| {
            e.account_id == account_id
                && e.credit_id == credit_id
                && e.idempotency_key == idempotency_key
        }) {
            entry.status = status.to_string();
            entry.outcome = outcome.map(str::to_string);
            entry.updated_at_secs = observed_at_secs;
        }
    }

    fn save_atomic(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create journal directory `{}`: {err}",
                    parent.display()
                )
            })?;
        }

        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("failed to serialize codex reset journal: {err}"))?;

        let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(format!(".tmp.{}.{seq}", std::process::id()));
        let tmp_path = PathBuf::from(tmp_os);

        let write_result = (|| -> io::Result<()> {
            let mut file = File::create(&tmp_path)?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed to write temporary codex reset journal `{}`: {err}",
                tmp_path.display()
            ));
        }

        if let Err(err) = fs::rename(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!(
                "failed to rename codex reset journal into `{}`: {err}",
                path.display()
            ));
        }

        Ok(())
    }
}

fn generate_idempotency_key(account_id: &str, credit_id: &str, observed_at_secs: u64) -> String {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);

    let mut hasher = Sha256::new();
    hasher.update(account_id.as_bytes());
    hasher.update(b":");
    hasher.update(credit_id.as_bytes());
    hasher.update(b":");
    hasher.update(observed_at_secs.to_le_bytes());
    hasher.update(now_nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(seq.to_le_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set UUID v4 version and RFC 4122 variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

#[cfg(test)]
#[test]
fn onboarding_key_matches_qualified_seat_proof_and_separates_workspaces() {
    let one = onboarding_key("org-123", "Member@Example.Test", Some("Work"));
    assert_eq!(
        one,
        "c7bf32e4e02e1a26272a43acd60c0a5ab4695395fcff070d926cbc573683ceeb"
    );
    assert_ne!(
        one,
        onboarding_key("org-124", "Member@Example.Test", Some("Work"))
    );
    assert_ne!(one, onboarding_key("org-123", "Member@Example.Test", None));
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapor-codex-rpc-test-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_rate_limits_windows_credits_filtering_and_sorting() {
        let observed = 1_764_870_000u64;
        let payload = json!({
            "accountId": "acct_123",
            "email": "user@example.com",
            "ordinaryUsageAllowed": false,
            "rateLimitReachedType": "rate_limit_reached",
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": {
                        "usedPercent": 98.5,
                        "resetsAt": 1_764_880_000u64,
                        "windowDurationMins": 300
                    },
                    "secondary": {
                        "usedPercent": 42,
                        "resetsAt": 1_765_400_000u64,
                        "windowDurationMins": 10_080
                    }
                }
            },
            "rateLimitResetCredits": {
                "availableCount": 2,
                "credits": [
                    {
                        "creditId": "cred-later",
                        "status": "available",
                        "resetType": "codexRateLimits",
                        "expiresAt": observed + 7200
                    },
                    {
                        "creditId": "cred-expired",
                        "status": "available",
                        "resetType": "codexRateLimits",
                        "expiresAt": observed
                    },
                    {
                        "creditId": "cred-redeemed",
                        "status": "redeemed",
                        "resetType": "codexRateLimits",
                        "expiresAt": observed + 100
                    },
                    {
                        "creditId": "cred-other-type",
                        "status": "available",
                        "resetType": "otherLimits",
                        "expiresAt": observed + 50
                    },
                    {
                        "creditId": "cred-earliest",
                        "status": "available",
                        "resetType": "codexRateLimits",
                        "expiresAt": observed + 1800
                    },
                    {
                        "creditId": "cred-no-expiry",
                        "status": "available",
                        "resetType": "codexRateLimits"
                    }
                ]
            }
        });

        let reading = parse_rate_limits_response(&payload, observed).expect("parse response");
        assert_eq!(reading.account_id.as_deref(), Some("acct_123"));
        assert_eq!(reading.email.as_deref(), Some("user@example.com"));
        assert!(!reading.ordinary_usage_allowed);
        assert!(reading.rate_limit_reached);
        assert!(reading.usage.earned_reset_available);
        assert_eq!(reading.usage.observed_at_secs, observed);

        let five_hour = reading.usage.five_hour.expect("five_hour");
        assert_eq!(five_hour.used, BasisPoints(9_850));
        assert_eq!(five_hour.resets_at_secs, Some(1_764_880_000));
        assert_eq!(five_hour.window_secs, 18_000);

        let weekly = reading.usage.weekly.expect("weekly");
        assert_eq!(weekly.used, BasisPoints(4_200));
        assert_eq!(weekly.resets_at_secs, Some(1_765_400_000));
        assert_eq!(weekly.window_secs, 604_800);

        let ids: Vec<&str> = reading
            .available_credits
            .iter()
            .map(|c| c.credit_id.as_str())
            .collect();
        assert_eq!(ids, vec!["cred-earliest", "cred-later", "cred-no-expiry"]);
    }

    #[test]
    fn parse_rate_limits_fallback_and_no_credits() {
        let observed = 1_764_870_000u64;
        let payload = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "primary": {
                    "usedPercent": 150.0,
                    "resetsAt": 1_764_880_000u64
                },
                "secondary": {
                    "usedPercent": -10.0
                }
            },
            "rateLimitResetCredits": {
                "availableCount": 0,
                "credits": []
            }
        });

        let reading = parse_rate_limits_response(&payload, observed).expect("parse fallback");
        assert!(reading.ordinary_usage_allowed);
        assert!(!reading.rate_limit_reached);
        assert!(!reading.usage.earned_reset_available);
        assert!(reading.available_credits.is_empty());
        assert_eq!(
            reading.usage.five_hour.as_ref().map(|w| w.used),
            Some(BasisPoints::FULL)
        );
        assert_eq!(
            reading.usage.five_hour.as_ref().map(|w| w.window_secs),
            Some(DEFAULT_FIVE_HOUR_SECS)
        );
        assert_eq!(
            reading.usage.weekly.as_ref().map(|w| w.used),
            Some(BasisPoints::ZERO)
        );
        assert_eq!(
            reading.usage.weekly.as_ref().map(|w| w.window_secs),
            Some(DEFAULT_WEEKLY_SECS)
        );
    }

    #[test]
    fn parse_rate_limits_single_weekly_primary_and_gated_earned_reset() {
        let observed = 1_796_538_905u64;
        // Real prolite payload shape: primary is a 7-day window (10080 mins), secondary is null,
        // rateLimitReachedType is nested inside rateLimits.
        let exhausted_payload = json!({
            "ordinaryUsageAllowed": false,
            "rateLimits": {
                "primary": {
                    "usedPercent": 100,
                    "windowDurationMins": 10080,
                    "resetsAt": 1_797_131_621u64
                },
                "secondary": null,
                "rateLimitReachedType": "rate_limit_reached"
            },
            "rateLimitResetCredits": {
                "availableCount": 1,
                "credits": [
                    {
                        "id": "RateLimitResetCredit_abc",
                        "resetType": "codexRateLimits",
                        "status": "available",
                        "expiresAt": observed + 3600
                    }
                ]
            }
        });

        let reading = parse_rate_limits_response(&exhausted_payload, observed).unwrap();
        assert!(reading.rate_limit_reached);
        assert!(!reading.ordinary_usage_allowed);
        assert!(reading.usage.earned_reset_available);
        assert!(reading.usage.five_hour.is_none());
        let weekly = reading.usage.weekly.expect("7d primary mapped to weekly");
        assert_eq!(weekly.used, BasisPoints::FULL);
        assert_eq!(weekly.window_secs, 604_800);

        // When ordinary usage is still allowed, available credits must NOT advertise Claim Reset.
        let open_payload = json!({
            "ordinaryUsageAllowed": true,
            "rateLimits": {
                "primary": {
                    "usedPercent": 20,
                    "windowDurationMins": 10080,
                    "resetsAt": 1_797_131_621u64
                },
                "secondary": null
            },
            "rateLimitResetCredits": {
                "availableCount": 1,
                "credits": [
                    {
                        "id": "RateLimitResetCredit_abc",
                        "resetType": "codexRateLimits",
                        "status": "available",
                        "expiresAt": observed + 3600
                    }
                ]
            }
        });
        let open_reading = parse_rate_limits_response(&open_payload, observed).unwrap();
        assert!(open_reading.ordinary_usage_allowed);
        assert!(!open_reading.rate_limit_reached);
        assert_eq!(open_reading.available_credits.len(), 1);
        assert!(!open_reading.usage.earned_reset_available);
    }

    #[cfg(unix)]
    fn write_mock_codex(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        fs::write(&path, body).expect("write mock codex script");
        let mut perms = fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod +x");
        path
    }

    #[cfg(unix)]
    #[test]
    fn onboarding_missing_limits_id_retains_subject_but_conflicting_id_declines() {
        let dir = unique_temp_dir("onboard-subject");
        let bin = write_mock_codex(
            &dir,
            "fake-codex",
            r#"#!/usr/bin/env python3
import json, pathlib, sys
for line in sys.stdin:
    msg=json.loads(line)
    if 'id' not in msg: continue
    kind=msg.get('method')
    if kind=='initialize': out={}
    elif kind=='account/read':
        assert msg['params']['refreshToken'] is False
        out={'account':{'type':'chatgpt','email':'test@example.test','accountId':'expected'}}
    elif kind=='account/rateLimits/read':
        if pathlib.Path('notify').exists():
            print(json.dumps({'method':'account/updated','params':{}}), flush=True)
        out={'accountId':'conflict'} if pathlib.Path('conflict').exists() else ({'accountId':'expected'} if pathlib.Path('notify').exists() else {'rateLimits': {}})
    else: break
    print(json.dumps({'id':msg['id'],'result':out}), flush=True)
"#,
        );
        let lookup = || onboarding_login(bin.to_str().unwrap(), &dir, true, Duration::from_secs(2));
        let observed = lookup().unwrap();
        assert_eq!(observed.email, "test@example.test");
        assert!(observed.identity.is_none());
        fs::write(dir.join("notify"), "").unwrap();
        let confirmed = lookup().unwrap();
        assert_eq!(confirmed.email, "test@example.test");
        assert!(confirmed.identity.is_none());
        fs::write(dir.join("conflict"), "").unwrap();
        assert!(lookup().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn weekly_only_primary_is_a_weekly_meter() {
        let raw = json!({"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":5,"windowDurationMins":10080}},"spark":{"primary":{"usedPercent":9,"windowDurationMins":10080}}}});
        let usage = parse_rate_limits_response(&raw, 1).unwrap().usage;
        assert!(usage.five_hour.is_none());
        assert_eq!(usage.weekly.unwrap().used, BasisPoints(500));
        assert!(usage.groups[0].five_hour.is_none());
        assert_eq!(
            usage.groups[0].weekly.as_ref().unwrap().used,
            BasisPoints(900)
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejected_initialization_prevents_usage_and_reset_mutation() {
        let dir = unique_temp_dir("initialize-rejected");
        let journal_path = dir.join("resets.json");
        let bin = write_mock_codex(
            &dir,
            "mock-codex",
            r#"#!/usr/bin/env python3
import json, sys
req = json.loads(sys.stdin.readline())
assert req["method"] == "initialize"
print(json.dumps({"id": req["id"], "error": {"code": -32600, "message": "initialization rejected"}}), flush=True)
# Any account request after a rejected handshake is a protocol violation.
assert not sys.stdin.readline()
"#,
        );
        let probe_error = probe_codex_usage_sync(
            bin.to_str().unwrap(),
            None,
            1_764_870_000,
            Duration::from_secs(2),
        )
        .expect_err("rejected initialization must stop probing");
        assert!(probe_error.contains("`initialize` failed"));

        let claim_error = claim_codex_reset_sync(
            bin.to_str().unwrap(),
            None,
            "codex:test",
            &journal_path,
            1_764_870_000,
            Duration::from_secs(2),
        )
        .expect_err("rejected initialization must stop reset claiming");
        assert!(claim_error.contains("`initialize` failed"));
        assert!(!journal_path.exists());
        assert!(!lock_path_for(&journal_path).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn initialization_uses_the_probe_deadline() {
        let dir = unique_temp_dir("initialize-timeout");
        let bin = write_mock_codex(
            &dir,
            "mock-codex",
            "#!/bin/sh\nwhile IFS= read -r line; do :; done\n",
        );
        let error = probe_codex_usage_sync(
            bin.to_str().unwrap(),
            None,
            1_764_870_000,
            Duration::from_millis(50),
        )
        .expect_err("a silent initialization must time out");
        assert!(error.contains("timed out waiting for JSON-RPC `initialize`"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_probe_codex_usage_happy_path() {
        let dir = unique_temp_dir("probe-happy");
        let codex_home = dir.join("codex-home");
        fs::create_dir_all(&codex_home).unwrap();
        let observed = 1_764_870_000u64;

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

assert "app-server" in sys.argv and "--listen" in sys.argv and "stdio://" in sys.argv
assert os.environ.get("CODEX_HOME") == {codex_home:?}

# Emit a notification before responding to verify notifications are skipped.
print(json.dumps({{"jsonrpc": "2.0", "method": "codex/ready", "params": {{}}}}), flush=True)

initialized = False
acknowledged = False
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    rid = req.get("id")
    if method == "initialize":
        assert not initialized
        assert req["params"]["clientInfo"]["name"] == "vapor"
        initialized = True
        print(json.dumps({{"id": rid, "result": {{"userAgent": "mock-codex"}}}}), flush=True)
        continue
    if method == "initialized":
        assert initialized and not acknowledged and "id" not in req
        acknowledged = True
        continue
    if not acknowledged:
        print(json.dumps({{"id": rid, "error": {{"code": -32600, "message": "Not initialized"}}}}), flush=True)
        continue
    if method == "account/read":
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "account": {{
                    "type": "chatgpt",
                    "accountId": "acct_probe_1",
                    "email": "probe@example.com"
                }}
            }}
        }}
    elif method == "account/rateLimits/read":
        # Interleave a notification right before the response.
        print(json.dumps({{"jsonrpc": "2.0", "method": "heartbeat", "params": {{}}}}), flush=True)
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "accountId": "acct_probe_1",
                "ordinaryUsageAllowed": True,
                "rateLimitReachedType": None,
                "rateLimitsByLimitId": {{
                    "codex": {{
                        "primary": {{
                            "usedPercent": 35,
                            "resetsAt": {resets_5h},
                            "windowDurationMins": 300
                        }},
                        "secondary": {{
                            "usedPercent": 60,
                            "resetsAt": {resets_7d},
                            "windowDurationMins": 10080
                        }}
                    }}
                }},
                "rateLimitResetCredits": {{
                    "availableCount": 1,
                    "credits": [
                        {{
                            "creditId": "cred-abc",
                            "status": "available",
                            "resetType": "codexRateLimits",
                            "expiresAt": {credit_exp}
                        }}
                    ]
                }}
            }}
        }}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "error": {{"code": -32601, "message": "unknown"}}}}
    print(json.dumps(resp), flush=True)
"#,
            codex_home = codex_home.to_string_lossy(),
            resets_5h = observed + 3600,
            resets_7d = observed + 86400,
            credit_exp = observed + 7200,
        );

        let bin = write_mock_codex(&dir, "mock-codex", &script);
        let reading = probe_codex_usage_sync(
            bin.to_str().unwrap(),
            Some(&codex_home),
            observed,
            Duration::from_secs(5),
        )
        .expect("probe should succeed");

        assert_eq!(reading.account_id.as_deref(), Some("acct_probe_1"));
        assert_eq!(reading.email.as_deref(), Some("probe@example.com"));
        assert!(reading.ordinary_usage_allowed);
        assert!(!reading.rate_limit_reached);
        // Ordinary usage is allowed (35%/60%), so earned_reset_available stays false even though a credit exists.
        assert!(!reading.usage.earned_reset_available);
        assert_eq!(reading.usage.five_hour.unwrap().used, BasisPoints(3_500));
        assert_eq!(reading.usage.weekly.unwrap().used, BasisPoints(6_000));
        assert_eq!(reading.available_credits.len(), 1);
        assert_eq!(reading.available_credits[0].credit_id, "cred-abc");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_claim_codex_reset_happy_path_persists_journal_before_consume() {
        let dir = unique_temp_dir("claim-happy");
        let journal_path = dir.join("codex-resets.json");
        let observed = 1_764_870_000u64;

        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

journal_path = {journal_path:?}
consumed = False

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    rid = req.get("id")
    params = req.get("params", {{}})
    if method == "initialize":
        resp = {{"id": rid, "result": {{"userAgent": "mock-codex"}}}}
    elif method == "initialized":
        continue
    elif method == "account/read":
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{"account": {{"type": "chatgpt", "accountId": "acct_claim_1"}}}}
        }}
    elif method == "account/rateLimits/read":
        if not consumed:
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{
                    "accountId": "acct_claim_1",
                    "ordinaryUsageAllowed": False,
                    "rateLimitReachedType": "rate_limit_reached",
                    "rateLimitsByLimitId": {{
                        "codex": {{
                            "primary": {{"usedPercent": 100, "resetsAt": {resets_5h}, "windowDurationMins": 300}}
                        }}
                    }},
                    "rateLimitResetCredits": {{
                        "availableCount": 2,
                        "credits": [
                            {{"creditId": "cred-late", "status": "available", "resetType": "codexRateLimits", "expiresAt": {late_exp}}},
                            {{"creditId": "cred-early", "status": "available", "resetType": "codexRateLimits", "expiresAt": {early_exp}}}
                        ]
                    }}
                }}
            }}
        else:
            resp = {{
                "jsonrpc": "2.0",
                "id": rid,
                "result": {{
                    "accountId": "acct_claim_1",
                    "ordinaryUsageAllowed": True,
                    "rateLimitReachedType": None,
                    "rateLimitsByLimitId": {{
                        "codex": {{
                            "primary": {{"usedPercent": 0, "resetsAt": {resets_5h}, "windowDurationMins": 300}}
                        }}
                    }},
                    "rateLimitResetCredits": {{"availableCount": 1, "credits": []}}
                }}
            }}
    elif method == "account/rateLimitResetCredit/consume":
        key = params.get("idempotencyKey")
        cid = params.get("creditId")
        # Verify the journal was atomically persisted with this pending key BEFORE consume!
        with open(journal_path, "r") as f:
            j = json.load(f)
        assert any(
            e["credit_id"] == cid and e["idempotency_key"] == key and e["status"] == "pending"
            for e in j.get("entries", [])
        ), f"journal missing pending entry before consume: {{j}}"
        assert cid == "cred-early", f"expected earliest credit, got {{cid}}"
        consumed = True
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{"outcome": "reset"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "error": {{"code": -32601, "message": "unknown"}}}}
    print(json.dumps(resp), flush=True)
"#,
            journal_path = journal_path.to_string_lossy(),
            resets_5h = observed + 3600,
            early_exp = observed + 1800,
            late_exp = observed + 7200,
        );

        let bin = write_mock_codex(&dir, "mock-codex", &script);
        let outcome = claim_codex_reset_sync(
            bin.to_str().unwrap(),
            None,
            "codex:acct_claim_1",
            &journal_path,
            observed,
            Duration::from_secs(5),
        )
        .expect("claim should succeed");

        assert_eq!(outcome.status, ClaimResetStatus::Restored);
        assert!(outcome.idempotency_key.is_some());
        let updated = outcome.updated_usage.expect("updated usage");
        assert_eq!(updated.five_hour.unwrap().used, BasisPoints::ZERO);

        // Verify journal was updated to restored and lock file was cleaned up.
        assert!(!lock_path_for(&journal_path).exists());
        let journal = ResetJournal::load(&journal_path).expect("load journal");
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].status, "restored");
        assert_eq!(journal.entries[0].credit_id, "cred-early");
        assert_eq!(
            Some(journal.entries[0].idempotency_key.clone()),
            outcome.idempotency_key
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_claim_codex_reset_no_credit_returns_not_offered() {
        let dir = unique_temp_dir("claim-no-credit");
        let journal_path = dir.join("codex-resets.json");
        let observed = 1_764_870_000u64;

        let script = r#"#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    rid = req.get("id")
    if method == "initialize":
        resp = {"id": rid, "result": {"userAgent": "mock-codex"}}
    elif method == "initialized":
        continue
    elif method == "account/read":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"account": {"type": "chatgpt"}}}
    elif method == "account/rateLimits/read":
        resp = {
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "ordinaryUsageAllowed": False,
                "rateLimitReachedType": "rate_limit_reached",
                "rateLimitResetCredits": {"availableCount": 0, "credits": []}
            }
        }
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "unexpected call"}}
    print(json.dumps(resp), flush=True)
"#;

        let bin = write_mock_codex(&dir, "mock-codex", script);
        let outcome = claim_codex_reset_sync(
            bin.to_str().unwrap(),
            None,
            "codex:empty",
            &journal_path,
            observed,
            Duration::from_secs(5),
        )
        .expect("claim should return NotOffered");

        assert_eq!(outcome.status, ClaimResetStatus::NotOffered);
        assert_eq!(outcome.idempotency_key, None);
        assert!(!lock_path_for(&journal_path).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_claim_codex_reset_reuses_pending_idempotency_key() {
        let dir = unique_temp_dir("claim-reuse-key");
        let journal_path = dir.join("codex-resets.json");
        let observed = 1_764_870_000u64;
        let existing_key = "11111111-2222-4333-8444-555555555555";

        let pre_journal = ResetJournal {
            entries: vec![ResetJournalEntry {
                account_id: "codex:retry".to_string(),
                credit_id: "cred-sticky".to_string(),
                idempotency_key: existing_key.to_string(),
                status: "pending".to_string(),
                created_at_secs: observed - 30,
                updated_at_secs: observed - 30,
                outcome: None,
            }],
        };
        pre_journal.save_atomic(&journal_path).unwrap();

        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

expected_key = {existing_key:?}
consumed = False

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    method = req.get("method")
    rid = req.get("id")
    params = req.get("params", {{}})
    if method == "initialize":
        resp = {{"id": rid, "result": {{"userAgent": "mock-codex"}}}}
    elif method == "initialized":
        continue
    elif method == "account/read":
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{"account": {{"type": "chatgpt"}}}}}}
    elif method == "account/rateLimits/read":
        resp = {{
            "jsonrpc": "2.0",
            "id": rid,
            "result": {{
                "ordinaryUsageAllowed": consumed,
                "rateLimitReachedType": None if consumed else "rate_limit_reached",
                "rateLimitResetCredits": {{
                    "availableCount": 0 if consumed else 1,
                    "credits": [] if consumed else [
                        {{
                            "creditId": "cred-sticky",
                            "status": "available",
                            "resetType": "codexRateLimits",
                            "expiresAt": {credit_exp}
                        }}
                    ]
                }}
            }}
        }}
    elif method == "account/rateLimitResetCredit/consume":
        assert params.get("idempotencyKey") == expected_key, f"wrong key: {{params}}"
        assert params.get("creditId") == "cred-sticky"
        consumed = True
        resp = {{"jsonrpc": "2.0", "id": rid, "result": {{"outcome": "alreadyRedeemed"}}}}
    else:
        resp = {{"jsonrpc": "2.0", "id": rid, "error": {{"code": -32601, "message": "unknown"}}}}
    print(json.dumps(resp), flush=True)
"#,
            existing_key = existing_key,
            credit_exp = observed + 3600,
        );

        let bin = write_mock_codex(&dir, "mock-codex", &script);
        let outcome = claim_codex_reset_sync(
            bin.to_str().unwrap(),
            None,
            "codex:retry",
            &journal_path,
            observed,
            Duration::from_secs(5),
        )
        .expect("retry claim should succeed");

        assert_eq!(outcome.status, ClaimResetStatus::Restored);
        assert_eq!(outcome.idempotency_key.as_deref(), Some(existing_key));

        let journal = ResetJournal::load(&journal_path).expect("load journal");
        assert_eq!(journal.entries.len(), 1);
        assert_eq!(journal.entries[0].idempotency_key, existing_key);
        assert_eq!(journal.entries[0].status, "restored");
        assert_eq!(
            journal.entries[0].outcome.as_deref(),
            Some("alreadyRedeemed")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    proptest! {
        #[test]
        fn parse_rate_limits_never_panics_and_clamps_basis_points(
            observed in 0u64..2_000_000_000u64,
            primary_pct in -500.0f64..500.0f64,
            secondary_pct in -500.0f64..500.0f64,
            primary_mins in 0u64..100_000u64,
            secondary_mins in 0u64..100_000u64,
            ordinary_allowed in any::<bool>(),
            reached in any::<bool>(),
            credits in proptest::collection::vec(
                (
                    "[a-z0-9_-]{0,12}",
                    prop_oneof![Just("available"), Just("redeemed"), Just("expired")],
                    prop_oneof![Just("codexRateLimits"), Just("other")],
                    proptest::option::of(0u64..2_000_000_000u64),
                ),
                0..16
            )
        ) {
            let credit_values: Vec<Value> = credits
                .into_iter()
                .map(|(id, status, reset_type, exp)| {
                    let mut obj = serde_json::Map::new();
                    obj.insert("creditId".to_string(), json!(id));
                    obj.insert("status".to_string(), json!(status));
                    obj.insert("resetType".to_string(), json!(reset_type));
                    if let Some(e) = exp {
                        obj.insert("expiresAt".to_string(), json!(e));
                    }
                    Value::Object(obj)
                })
                .collect();

            let payload = json!({
                "ordinaryUsageAllowed": ordinary_allowed,
                "rateLimitReachedType": if reached { Value::String("rate_limit_reached".to_string()) } else { Value::Null },
                "rateLimitsByLimitId": {
                    "codex": {
                        "primary": {
                            "usedPercent": primary_pct,
                            "windowDurationMins": primary_mins,
                        },
                        "secondary": {
                            "usedPercent": secondary_pct,
                            "windowDurationMins": secondary_mins,
                        }
                    }
                },
                "rateLimitResetCredits": {
                    "availableCount": credit_values.len(),
                    "credits": credit_values,
                }
            });

            let reading = parse_rate_limits_response(&payload, observed).unwrap();
            if let Some(w) = &reading.usage.five_hour {
                prop_assert!(w.used.0 <= BasisPoints::FULL.0);
            }
            if let Some(w) = &reading.usage.weekly {
                prop_assert!(w.used.0 <= BasisPoints::FULL.0);
            }
            prop_assert_eq!(
                reading.usage.earned_reset_available,
                !reading.available_credits.is_empty()
                    && (!reading.ordinary_usage_allowed || reading.rate_limit_reached)
            );
            for credit in &reading.available_credits {
                prop_assert!(!credit.credit_id.is_empty());
                if let Some(exp) = credit.expires_at_secs {
                    prop_assert!(exp > observed);
                }
            }
            for pair in reading.available_credits.windows(2) {
                let ordered = match (pair[0].expires_at_secs, pair[1].expires_at_secs) {
                    (Some(a), Some(b)) => a <= b,
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => pair[0].credit_id <= pair[1].credit_id,
                };
                prop_assert!(ordered);
            }
        }
    }
}
