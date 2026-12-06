//! Built-in Claude weekly reset verifier and claimer driven via `vapor-browser`.
//!
//! Talks to the local `vapor-browser` HTTP daemon (`VAPOR_BROWSER_URL`, default
//! `http://127.0.0.1:7846`) using each Claude account's isolated `WKWebsiteDataStore`
//! profile (`account_id`, e.g. `claude:benzguo`).
//!
//! Safety guarantees:
//! - Read-only checks (`check_claude_reset_via_browser`) NEVER open a tab for profiles
//!   that are not already persisted in `vapor-browser`, and NEVER click anything.
//! - Claims (`claim_claude_reset_via_browser`) acquire an exclusive lock, verify an
//!   unambiguous `"Reset for free"` control (excluding `"upgrade"`, `"buy"`, `"billing"`,
//!   and `"extra usage"`), persist a durable idempotency journal entry BEFORE clicking,
//!   and always close the opened tab on exit.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use vapor_proto::ClaimResetStatus;

/// Default URL of Claude's usage settings page where free weekly resets appear.
pub const DEFAULT_CLAUDE_USAGE_URL: &str = "https://claude.ai/settings/usage";

/// Default `vapor-browser` daemon URL when `VAPOR_BROWSER_URL` is unset.
pub const DEFAULT_BROWSER_URL: &str = "http://127.0.0.1:7846";

/// Environment variable overriding the `vapor-browser` daemon base URL.
pub const BROWSER_URL_ENV: &str = "VAPOR_BROWSER_URL";

/// Environment variable providing an optional Bearer token for `vapor-browser`.
pub const BROWSER_TOKEN_ENV: &str = "VAPOR_BROWSER_TOKEN";

/// Exact normalized label required on the reset button (case-insensitive).
pub const EXACT_OFFER_LABEL: &str = "reset for free";

/// Substrings that must NEVER be clicked under any circumstances.
pub const EXCLUDED_KEYWORDS: [&str; 4] = ["upgrade", "buy", "billing", "extra usage"];

const STALE_LOCK_AGE: Duration = Duration::from_secs(120);
const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const MAX_LOCK_WAIT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(400);
const SETTLED_GRACE: Duration = Duration::from_secs(3);
const CONFIRM_WAIT: Duration = Duration::from_secs(3);
const CONFIRM_POLL: Duration = Duration::from_millis(350);
const POST_CLICK_FLUSH: Duration = Duration::from_millis(1_500);
const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolves the `vapor-browser` daemon base URL from `VAPOR_BROWSER_URL` or the default.
pub fn resolve_browser_url() -> String {
    if let Ok(val) = std::env::var(BROWSER_URL_ENV) {
        let trimmed = val.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_BROWSER_URL.to_string()
}

/// Resolves an optional Bearer token for `vapor-browser` from `VAPOR_BROWSER_TOKEN`.
pub fn resolve_browser_token() -> Option<String> {
    std::env::var(BROWSER_TOKEN_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// A visible interactive button or link discovered on the Claude usage page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateControl {
    pub text: String,
    pub selector: String,
    #[serde(default = "default_tag_name")]
    pub tag_name: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default = "default_visible")]
    pub visible: bool,
}

fn default_tag_name() -> String {
    "button".to_string()
}

fn default_visible() -> bool {
    true
}

/// DOM snapshot returned by [`USAGE_PAGE_INSPECTION_JS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageObservation {
    pub url: String,
    #[serde(default = "default_ready_state")]
    pub ready_state: String,
    #[serde(default)]
    pub hydrated: bool,
    #[serde(default)]
    pub signed_in_email: Option<String>,
    #[serde(default)]
    pub is_login_page: bool,
    #[serde(default)]
    pub is_challenge_page: bool,
    #[serde(default)]
    pub candidates: Vec<CandidateControl>,
    #[serde(default)]
    pub page_text_sample: Option<String>,
}

fn default_ready_state() -> String {
    "complete".to_string()
}

/// Pure decision produced by [`decide_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectionDecision {
    Click { selector: String },
    NotOffered { reason: String },
    NotClaimed { reason: String },
}

/// Result of a read-only check against `https://claude.ai/settings/usage` via `vapor-browser`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeResetCheckOutcome {
    /// An unambiguous `"Reset for free"` control was observed on the hydrated page.
    OfferReady { selector: String },
    /// Page hydrated while signed in, and no `"Reset for free"` control was present.
    NotOffered { reason: String },
    /// The profile exists in `vapor-browser` but its `claude.ai` session needs sign-in.
    NeedsSignIn { reason: String },
    /// The account does not yet have a persisted profile in `vapor-browser`.
    NotConnected,
    /// `vapor-browser` was unreachable or the page could not be verified safely.
    Unavailable { reason: String },
}

impl ClaudeResetCheckOutcome {
    /// Returns `true` iff a real `"Reset for free"` offer was observed.
    pub fn is_offer_ready(&self) -> bool {
        matches!(self, Self::OfferReady { .. })
    }
}

/// Result of a Claude weekly reset claim attempt via `vapor-browser`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeResetClaimOutcome {
    pub status: ClaimResetStatus,
    pub reason: Option<String>,
    pub claim_url: Option<String>,
}

/// Normalizes visible control text (trim + collapse whitespace + ASCII lowercase).
pub fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Returns `true` iff `candidate` is an eligible, non-excluded exact `"Reset for free"` target.
pub fn is_eligible_reset_control(candidate: &CandidateControl) -> bool {
    if !candidate.visible || candidate.disabled {
        return false;
    }
    let normalized = normalize_text(&candidate.text);
    if normalized.is_empty() {
        return false;
    }
    for kw in EXCLUDED_KEYWORDS {
        if normalized.contains(kw) {
            return false;
        }
    }
    normalized == EXACT_OFFER_LABEL
}

/// Pure decision function mapping a [`PageObservation`] and optional expected email to an action.
pub fn decide_action(
    observation: &PageObservation,
    expected_email: Option<&str>,
) -> InspectionDecision {
    if observation.is_challenge_page {
        return InspectionDecision::NotClaimed {
            reason: "Claude requires browser verification in Vapor Browser".to_string(),
        };
    }

    if observation.is_login_page {
        return InspectionDecision::NotClaimed {
            reason: "Claude session requires sign-in".to_string(),
        };
    }

    if let Some(expected) = expected_email.map(str::trim).filter(|s| !s.is_empty())
        && let Some(actual) = observation
            .signed_in_email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        && !expected.eq_ignore_ascii_case(actual)
    {
        return InspectionDecision::NotClaimed {
            reason: format!(
                "Signed-in account ({actual}) does not match expected account ({expected})"
            ),
        };
    }

    let matches: Vec<&CandidateControl> = observation
        .candidates
        .iter()
        .filter(|c| is_eligible_reset_control(c))
        .collect();

    match matches.len() {
        0 => {
            if !observation.hydrated {
                InspectionDecision::NotClaimed {
                    reason: "Claude usage page did not finish loading".to_string(),
                }
            } else if !observation
                .url
                .to_ascii_lowercase()
                .contains("/settings/usage")
            {
                InspectionDecision::NotClaimed {
                    reason: format!(
                        "Claude redirected away from /settings/usage ({})",
                        observation.url
                    ),
                }
            } else {
                InspectionDecision::NotOffered {
                    reason: "No 'Reset for free' offer found on usage page".to_string(),
                }
            }
        }
        1 => InspectionDecision::Click {
            selector: matches[0].selector.clone(),
        },
        n => InspectionDecision::NotClaimed {
            reason: format!("Ambiguous page state: found {n} 'Reset for free' controls"),
        },
    }
}

/// Selects an unambiguous `"Reset for free"` confirmation button inside a modal dialog.
pub fn decide_confirm_action(candidates: &[CandidateControl]) -> Option<String> {
    let matches: Vec<&CandidateControl> = candidates
        .iter()
        .filter(|c| is_eligible_reset_control(c))
        .collect();
    if matches.len() == 1 {
        Some(matches[0].selector.clone())
    } else {
        None
    }
}

/// JavaScript snippet evaluated on `https://claude.ai/settings/usage` to collect a
/// JSON-serialized [`PageObservation`].
pub const USAGE_PAGE_INSPECTION_JS: &str = r#"(() => {
  const normalize = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const isVisible = (el) => {
    if (!el) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  };

  const url = window.location.href || '';
  const pathname = (window.location.pathname || '').toLowerCase();
  const bodyText = normalize(document.body ? document.body.innerText : '');
  const hydrated = document.readyState !== 'loading' && bodyText.length > 20;

  const hasPasswordOrEmailLogin =
    Boolean(document.querySelector('input[type="email"], input[name="email"], input[type="password"]')) &&
    !pathname.startsWith('/settings/usage');
  const isLoginPath =
    pathname.startsWith('/login') ||
    pathname.startsWith('/signin') ||
    pathname.startsWith('/auth');
  const isLoginPage = isLoginPath || hasPasswordOrEmailLogin;

  const lowerTitle = (document.title || '').toLowerCase();
  const lowerBody = bodyText.toLowerCase();
  const isChallengePage =
    Boolean(document.querySelector('#challenge-running, #cf-challenge-running, iframe[src*="challenges.cloudflare.com"]')) ||
    lowerTitle.includes('just a moment') ||
    lowerTitle.includes('attention required') ||
    lowerBody.includes('verify you are human') ||
    lowerBody.includes('checking if the site connection is secure');

  let signedInEmail = null;
  const emailRegex = /\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b/g;
  const emailsFound = new Set();
  const emailMatches = bodyText.match(emailRegex);
  if (emailMatches) {
    for (const match of emailMatches) {
      emailsFound.add(match.toLowerCase());
    }
  }
  if (emailsFound.size === 1) {
    signedInEmail = Array.from(emailsFound)[0];
  }

  const nodes = Array.from(document.querySelectorAll('button, a, [role="button"]'));
  const candidates = [];
  let index = 0;
  for (const el of nodes) {
    const text = normalize(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
    if (!text) continue;
    const visible = isVisible(el);
    const disabled = Boolean(el.disabled || el.getAttribute('aria-disabled') === 'true');
    const marker = `vapor-reset-${index++}`;
    el.setAttribute('data-vapor-reset-id', marker);
    candidates.push({
      text,
      selector: `[data-vapor-reset-id="${marker}"]`,
      tagName: (el.tagName || '').toLowerCase(),
      disabled,
      visible
    });
  }

  return JSON.stringify({
    url,
    readyState: document.readyState || 'loading',
    hydrated,
    signedInEmail,
    isLoginPage,
    isChallengePage,
    candidates,
    pageTextSample: bodyText.slice(0, 240)
  });
})();"#;

/// JavaScript snippet that inspects open modal dialogs for a confirmation button.
pub const CONFIRM_DIALOG_INSPECTION_JS: &str = r#"(() => {
  const normalize = (s) => (s || '').replace(/\s+/g, ' ').trim();
  const isVisible = (el) => {
    if (!el) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0;
  };

  const dialogs = Array.from(document.querySelectorAll('[role="dialog"], [aria-modal="true"], dialog'));
  const candidates = [];
  let index = 0;
  for (const dialog of dialogs) {
    if (!isVisible(dialog)) continue;
    const nodes = Array.from(dialog.querySelectorAll('button, a, [role="button"]'));
    for (const el of nodes) {
      const text = normalize(el.innerText || el.textContent || el.getAttribute('aria-label') || '');
      if (!text) continue;
      const visible = isVisible(el);
      const disabled = Boolean(el.disabled || el.getAttribute('aria-disabled') === 'true');
      const marker = `vapor-reset-confirm-${index++}`;
      el.setAttribute('data-vapor-reset-confirm-id', marker);
      candidates.push({
        text,
        selector: `[data-vapor-reset-confirm-id="${marker}"]`,
        tagName: (el.tagName || '').toLowerCase(),
        disabled,
        visible
      });
    }
  }
  return JSON.stringify(candidates);
})();"#;

/// Generates a safe JavaScript snippet that clicks the exact selector once if visible and enabled.
pub fn click_control_js(selector: &str) -> String {
    let encoded = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r#"(() => {{
  const selector = {encoded};
  if (!selector) return false;
  const el = document.querySelector(selector);
  if (!el) return false;
  if (el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
  const style = window.getComputedStyle(el);
  if (!style || style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') {{
    return false;
  }}
  el.click();
  return true;
}})();"#
    )
}

/// Checks whether a Claude account's `vapor-browser` profile currently shows an
/// unambiguous `"Reset for free"` offer on `https://claude.ai/settings/usage`.
///
/// Read-only: never clicks anything and never opens a tab if the profile is not
/// already persisted in `vapor-browser`.
pub fn check_claude_reset_via_browser(
    browser_url: &str,
    browser_token: Option<&str>,
    profile: &str,
    expected_email: Option<&str>,
    timeout: Duration,
) -> ClaudeResetCheckOutcome {
    let client = HttpBrowserClient::new(browser_url, browser_token);
    check_claude_reset_with_transport(&client, profile, expected_email, timeout)
}

fn check_claude_reset_with_transport<T: BrowserTransport>(
    client: &T,
    profile: &str,
    expected_email: Option<&str>,
    timeout: Duration,
) -> ClaudeResetCheckOutcome {
    let deadline = client.now() + timeout;

    let profiles = match client.list_connected_profiles(deadline) {
        Ok(p) => p,
        Err(reason) => return ClaudeResetCheckOutcome::Unavailable { reason },
    };

    if !profiles.iter().any(|p| p == profile) {
        return ClaudeResetCheckOutcome::NotConnected;
    }

    let tab_id = match client.open_tab(DEFAULT_CLAUDE_USAGE_URL, profile, deadline) {
        Ok(id) => id,
        Err(reason) => return ClaudeResetCheckOutcome::Unavailable { reason },
    };
    let _guard = TabGuard::new(client, tab_id.clone());

    match poll_for_decision(client, &tab_id, expected_email, deadline) {
        InspectionDecision::Click { selector } => ClaudeResetCheckOutcome::OfferReady { selector },
        InspectionDecision::NotOffered { reason } => ClaudeResetCheckOutcome::NotOffered { reason },
        InspectionDecision::NotClaimed { reason } => {
            if is_sign_in_reason(&reason) {
                ClaudeResetCheckOutcome::NeedsSignIn { reason }
            } else {
                ClaudeResetCheckOutcome::Unavailable { reason }
            }
        }
    }
}

/// Claims a Claude free weekly reset via `vapor-browser` using an exclusive lock
/// and durable pre-click idempotency journal.
#[allow(clippy::too_many_arguments)]
pub fn claim_claude_reset_via_browser(
    browser_url: &str,
    browser_token: Option<&str>,
    account_id: &str,
    expected_email: Option<&str>,
    window_key: &str,
    journal_path: &Path,
    observed_at_secs: u64,
    timeout: Duration,
) -> ClaudeResetClaimOutcome {
    let client = HttpBrowserClient::new(browser_url, browser_token);
    claim_claude_reset_with_transport(
        &client,
        account_id,
        expected_email,
        window_key,
        journal_path,
        observed_at_secs,
        timeout,
    )
}

fn claim_claude_reset_with_transport<T: BrowserTransport>(
    client: &T,
    account_id: &str,
    expected_email: Option<&str>,
    window_key: &str,
    journal_path: &Path,
    observed_at_secs: u64,
    timeout: Duration,
) -> ClaudeResetClaimOutcome {
    let deadline = client.now() + timeout;
    let claim_url = Some(DEFAULT_CLAUDE_USAGE_URL.to_string());

    let _lock = match JournalLockGuard::acquire(journal_path, deadline) {
        Ok(lock) => lock,
        Err(err) => {
            return ClaudeResetClaimOutcome {
                status: ClaimResetStatus::Unavailable,
                reason: Some(err),
                claim_url,
            };
        }
    };

    let mut journal = match ClaudeResetJournal::load(journal_path) {
        Ok(j) => j,
        Err(err) => {
            return ClaudeResetClaimOutcome {
                status: ClaimResetStatus::Unavailable,
                reason: Some(err),
                claim_url,
            };
        }
    };

    let idempotency_key = format!("{account_id}:{window_key}");
    if journal.contains(&idempotency_key) {
        return ClaudeResetClaimOutcome {
            status: ClaimResetStatus::NotClaimed,
            reason: Some(format!(
                "Reset already submitted for this weekly window ({idempotency_key})"
            )),
            claim_url,
        };
    }

    let profiles = match client.list_connected_profiles(deadline) {
        Ok(p) => p,
        Err(err) => {
            return ClaudeResetClaimOutcome {
                status: ClaimResetStatus::Unavailable,
                reason: Some(format!(
                    "Vapor Browser is unavailable ({err}). Open Vapor Browser and try again."
                )),
                claim_url,
            };
        }
    };

    if !profiles.iter().any(|p| p == account_id) {
        return ClaudeResetClaimOutcome {
            status: ClaimResetStatus::NotClaimed,
            reason: Some("Claude session requires sign-in in Vapor Browser".to_string()),
            claim_url,
        };
    }

    let tab_id = match client.open_tab(DEFAULT_CLAUDE_USAGE_URL, account_id, deadline) {
        Ok(id) => id,
        Err(err) => {
            return ClaudeResetClaimOutcome {
                status: ClaimResetStatus::NotClaimed,
                reason: Some(format!("Failed to open Claude usage page: {err}")),
                claim_url,
            };
        }
    };
    let _guard = TabGuard::new(client, tab_id.clone());

    let selector = match poll_for_decision(client, &tab_id, expected_email, deadline) {
        InspectionDecision::Click { selector } => selector,
        InspectionDecision::NotOffered { reason } => {
            return ClaudeResetClaimOutcome {
                status: ClaimResetStatus::NotOffered,
                reason: Some(reason),
                claim_url,
            };
        }
        InspectionDecision::NotClaimed { reason } => {
            return ClaudeResetClaimOutcome {
                status: ClaimResetStatus::NotClaimed,
                reason: Some(reason),
                claim_url,
            };
        }
    };

    // Persist idempotency entry BEFORE clicking so a crash mid-click never double-claims.
    journal.record(
        &idempotency_key,
        account_id,
        DEFAULT_CLAUDE_USAGE_URL,
        "submitted",
        observed_at_secs,
    );
    if let Err(err) = journal.save_atomic(journal_path) {
        return ClaudeResetClaimOutcome {
            status: ClaimResetStatus::Unavailable,
            reason: Some(format!(
                "Failed to persist Claude reset journal before click: {err}"
            )),
            claim_url,
        };
    }

    let click_expr = click_control_js(&selector);
    let clicked = match client.eval_js(&tab_id, &click_expr, deadline) {
        Ok(val) => val.as_bool() == Some(true),
        Err(_) => false,
    };
    if !clicked {
        return ClaudeResetClaimOutcome {
            status: ClaimResetStatus::NotClaimed,
            reason: Some("Failed to click 'Reset for free' button".to_string()),
            claim_url,
        };
    }

    // Handle optional confirmation modal if one appears.
    let confirm_deadline = deadline.min(client.now() + CONFIRM_WAIT);
    while client.now() < confirm_deadline {
        let remaining = confirm_deadline.saturating_duration_since(client.now());
        client.sleep(CONFIRM_POLL.min(remaining));
        if let Ok(val) = client.eval_js(&tab_id, CONFIRM_DIALOG_INSPECTION_JS, confirm_deadline)
            && let Some(raw) = val.as_str()
            && let Ok(candidates) = serde_json::from_str::<Vec<CandidateControl>>(raw)
            && let Some(confirm_selector) = decide_confirm_action(&candidates)
        {
            let _ = client.eval_js(&tab_id, &click_control_js(&confirm_selector), deadline);
            break;
        }
    }

    let flush_wait = POST_CLICK_FLUSH.min(deadline.saturating_duration_since(client.now()));
    if !flush_wait.is_zero() {
        client.sleep(flush_wait);
    }

    ClaudeResetClaimOutcome {
        status: ClaimResetStatus::Submitted,
        reason: Some("Clicked 'Reset for free' on Claude usage page".to_string()),
        claim_url,
    }
}

fn is_sign_in_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("sign-in")
        || lower.contains("sign in")
        || lower.contains("login")
        || lower.contains("verification")
}

fn poll_for_decision<T: BrowserTransport>(
    client: &T,
    tab_id: &str,
    expected_email: Option<&str>,
    deadline: Instant,
) -> InspectionDecision {
    let mut first_hydrated_at: Option<Instant> = None;
    let mut last_decision = InspectionDecision::NotClaimed {
        reason: "Timed out waiting for Claude usage page".to_string(),
    };

    while client.now() < deadline {
        if let Ok(val) = client.eval_js(tab_id, USAGE_PAGE_INSPECTION_JS, deadline)
            && let Some(raw) = val.as_str()
            && let Ok(obs) = serde_json::from_str::<PageObservation>(raw)
        {
            let decision = decide_action(&obs, expected_email);
            last_decision = decision.clone();

            match decision {
                InspectionDecision::Click { .. } => return decision,
                InspectionDecision::NotClaimed { ref reason } => {
                    if (obs.is_login_page || obs.is_challenge_page) && obs.hydrated {
                        return decision;
                    }
                    if reason.starts_with("Signed-in account")
                        || reason.starts_with("Ambiguous page state")
                    {
                        return decision;
                    }
                }
                InspectionDecision::NotOffered { .. } => {
                    if obs.hydrated {
                        let start = *first_hydrated_at.get_or_insert_with(|| client.now());
                        if client.now().saturating_duration_since(start) >= SETTLED_GRACE {
                            return decision;
                        }
                    }
                }
            }
        }

        let remaining = deadline.saturating_duration_since(client.now());
        if remaining.is_zero() {
            break;
        }
        client.sleep(POLL_INTERVAL.min(remaining));
    }

    last_decision
}

trait BrowserTransport {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, duration: Duration) {
        thread::sleep(duration);
    }

    fn list_connected_profiles(&self, deadline: Instant) -> Result<Vec<String>, String>;
    fn open_tab(&self, url: &str, profile: &str, deadline: Instant) -> Result<String, String>;
    fn eval_js(&self, tab_id: &str, expression: &str, deadline: Instant) -> Result<Value, String>;
    fn close_tab(&self, tab_id: &str);
}

struct HttpBrowserClient<'a> {
    base_url: &'a str,
    token: Option<&'a str>,
}

impl<'a> HttpBrowserClient<'a> {
    fn new(base_url: &'a str, token: Option<&'a str>) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/'),
            token,
        }
    }
}

impl BrowserTransport for HttpBrowserClient<'_> {
    fn list_connected_profiles(&self, deadline: Instant) -> Result<Vec<String>, String> {
        let resp = http_json_request(
            self.base_url,
            "GET",
            "/profiles",
            None,
            self.token,
            deadline,
        )?;
        let ok = resp.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if !ok {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown vapor-browser error");
            return Err(err.to_string());
        }

        let mut names = Vec::new();
        if let Some(arr) = resp
            .get("data")
            .and_then(|d| d.get("profiles"))
            .and_then(Value::as_array)
        {
            for item in arr {
                let persisted = item
                    .get("persisted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let open_tabs = item.get("openTabs").and_then(Value::as_u64).unwrap_or(0);
                if (persisted || open_tabs > 0)
                    && let Some(name) = item.get("profile").and_then(Value::as_str)
                {
                    names.push(name.to_string());
                }
            }
        }
        Ok(names)
    }

    fn open_tab(&self, url: &str, profile: &str, deadline: Instant) -> Result<String, String> {
        let body = json!({
            "openTab": {
                "url": url,
                "profile": profile,
            }
        });
        let resp = http_json_request(
            self.base_url,
            "POST",
            "/rpc",
            Some(&body),
            self.token,
            deadline,
        )?;
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("openTab failed");
            return Err(err.to_string());
        }
        resp.get("data")
            .and_then(|d| d.get("tabId"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| "openTab response missing data.tabId".to_string())
    }

    fn eval_js(&self, tab_id: &str, expression: &str, deadline: Instant) -> Result<Value, String> {
        let body = json!({
            "eval": {
                "tabId": tab_id,
                "expression": expression,
            }
        });
        let resp = http_json_request(
            self.base_url,
            "POST",
            "/rpc",
            Some(&body),
            self.token,
            deadline,
        )?;
        if resp.get("ok").and_then(Value::as_bool) != Some(true) {
            let err = resp
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("eval failed");
            return Err(err.to_string());
        }
        Ok(resp
            .get("data")
            .and_then(|d| d.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn close_tab(&self, tab_id: &str) {
        let body = json!({
            "closeTab": {
                "tabId": tab_id,
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let _ = http_json_request(
            self.base_url,
            "POST",
            "/rpc",
            Some(&body),
            self.token,
            deadline,
        );
    }
}

struct TabGuard<'a, T: BrowserTransport> {
    client: &'a T,
    tab_id: String,
}

impl<'a, T: BrowserTransport> TabGuard<'a, T> {
    fn new(client: &'a T, tab_id: String) -> Self {
        Self { client, tab_id }
    }
}

impl<T: BrowserTransport> Drop for TabGuard<'_, T> {
    fn drop(&mut self) {
        self.client.close_tab(&self.tab_id);
    }
}

fn parse_http_host_port(base_url: &str) -> Result<(String, u16, String), String> {
    let rest = base_url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported vapor-browser URL scheme: {base_url}"))?;
    let (authority, prefix) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("missing host in vapor-browser URL: {base_url}"));
    }
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| format!("invalid IPv6 host in URL: {base_url}"))?;
        let host = &stripped[..end];
        let after = &stripped[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>()
                .map_err(|_| format!("invalid port in URL: {base_url}"))?
        } else {
            80
        };
        (host.to_string(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .map_err(|_| format!("invalid port in URL: {base_url}"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };

    Ok((host, port, prefix.to_string()))
}

fn http_json_request(
    base_url: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: Option<&str>,
    deadline: Instant,
) -> Result<Value, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("timed out before contacting vapor-browser".to_string());
    }

    let (host, port, prefix) = parse_http_host_port(base_url)?;
    let addr: SocketAddr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("failed resolving {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no socket address resolved for {host}:{port}"))?;

    let mut stream = TcpStream::connect_timeout(&addr, remaining.min(Duration::from_secs(3)))
        .map_err(|e| format!("failed connecting to vapor-browser at {host}:{port}: {e}"))?;
    let io_timeout = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));

    let body_bytes = match body {
        Some(v) => serde_json::to_vec(v).map_err(|e| format!("failed encoding JSON body: {e}"))?,
        None => Vec::new(),
    };

    let full_path = format!("{prefix}{path}");
    let mut req = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    if !body_bytes.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.write_all(&body_bytes))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed writing HTTP request to vapor-browser: {e}"))?;

    let mut raw = Vec::new();
    stream
        .take((MAX_HTTP_RESPONSE_BYTES as u64) + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("failed reading HTTP response from vapor-browser: {e}"))?;

    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response from vapor-browser".to_string())?;
    let header_str = String::from_utf8_lossy(&raw[..header_end]);
    let status_line = header_str.lines().next().unwrap_or("");
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let is_chunked = header_str.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });

    let body_slice = &raw[header_end + 4..];
    let decoded_body = if is_chunked {
        decode_chunked_body(body_slice)?
    } else {
        body_slice.to_vec()
    };

    if status_code >= 400 {
        let snippet = String::from_utf8_lossy(&decoded_body);
        return Err(format!(
            "vapor-browser HTTP {status_code}: {}",
            snippet.trim()
        ));
    }

    serde_json::from_slice(&decoded_body)
        .map_err(|e| format!("invalid JSON from vapor-browser: {e}"))
}

fn decode_chunked_body(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(crlf) = data.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&data[..crlf])
            .map_err(|_| "invalid chunk size encoding".to_string())?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| format!("invalid hex chunk size: {size_str}"))?;
        data = &data[crlf + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            return Err("truncated chunked HTTP body".to_string());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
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

        let mut os = journal_path.as_os_str().to_os_string();
        os.push(".lock");
        let lock_path = PathBuf::from(os);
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
                            "timed out acquiring claude reset journal lock `{}`",
                            lock_path.display()
                        ));
                    }
                    thread::sleep(LOCK_RETRY_INTERVAL.min(remaining));
                }
                Err(err) => {
                    return Err(format!(
                        "failed to acquire claude reset journal lock `{}`: {err}",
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
struct ClaudeResetJournal {
    #[serde(default)]
    entries: Vec<ClaudeResetJournalEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaudeResetJournalEntry {
    idempotency_key: String,
    account_id: String,
    claim_url: String,
    status: String,
    recorded_at_secs: u64,
}

impl ClaudeResetJournal {
    fn load(path: &Path) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(raw) => {
                if raw.trim().is_empty() {
                    return Ok(Self::default());
                }
                serde_json::from_str(&raw).map_err(|err| {
                    format!(
                        "failed to parse claude reset journal `{}`: {err}",
                        path.display()
                    )
                })
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(format!(
                "failed to read claude reset journal `{}`: {err}",
                path.display()
            )),
        }
    }

    fn contains(&self, idempotency_key: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.idempotency_key == idempotency_key)
    }

    fn record(
        &mut self,
        idempotency_key: &str,
        account_id: &str,
        claim_url: &str,
        status: &str,
        recorded_at_secs: u64,
    ) {
        if self.contains(idempotency_key) {
            return;
        }
        self.entries.push(ClaudeResetJournalEntry {
            idempotency_key: idempotency_key.to_string(),
            account_id: account_id.to_string(),
            claim_url: claim_url.to_string(),
            status: status.to_string(),
            recorded_at_secs,
        });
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
        let encoded = serde_json::to_vec_pretty(self)
            .map_err(|err| format!("failed to encode claude reset journal: {err}"))?;
        let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
        {
            let mut f = File::create(&tmp_path).map_err(|err| {
                format!(
                    "failed to create temp journal `{}`: {err}",
                    tmp_path.display()
                )
            })?;
            f.write_all(&encoded)
                .and_then(|()| f.sync_all())
                .map_err(|err| {
                    format!(
                        "failed to write temp journal `{}`: {err}",
                        tmp_path.display()
                    )
                })?;
        }
        fs::rename(&tmp_path, path).map_err(|err| {
            let _ = fs::remove_file(&tmp_path);
            format!(
                "failed to replace claude reset journal `{}`: {err}",
                path.display()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockBrowser {
        now: Mutex<Instant>,
        profiles: Vec<String>,
        observation: Value,
        opened: Mutex<usize>,
        closed: Mutex<usize>,
        clicks: Mutex<usize>,
    }

    impl MockBrowser {
        fn new(profiles: Vec<&str>, observation: Value) -> Self {
            Self {
                now: Mutex::new(Instant::now()),
                profiles: profiles.into_iter().map(str::to_string).collect(),
                observation,
                opened: Mutex::new(0),
                closed: Mutex::new(0),
                clicks: Mutex::new(0),
            }
        }
    }

    impl BrowserTransport for MockBrowser {
        fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }
        fn sleep(&self, duration: Duration) {
            *self.now.lock().unwrap() += duration;
        }

        fn list_connected_profiles(&self, _deadline: Instant) -> Result<Vec<String>, String> {
            Ok(self.profiles.clone())
        }

        fn open_tab(
            &self,
            _url: &str,
            _profile: &str,
            _deadline: Instant,
        ) -> Result<String, String> {
            *self.opened.lock().unwrap() += 1;
            Ok("tab_mock".to_string())
        }

        fn eval_js(
            &self,
            _tab_id: &str,
            expression: &str,
            _deadline: Instant,
        ) -> Result<Value, String> {
            if expression.contains("el.click()") {
                *self.clicks.lock().unwrap() += 1;
                return Ok(Value::Bool(true));
            }
            if expression.contains("vapor-reset-confirm") {
                return Ok(Value::String("[]".to_string()));
            }
            Ok(Value::String(self.observation.to_string()))
        }

        fn close_tab(&self, _tab_id: &str) {
            *self.closed.lock().unwrap() += 1;
        }
    }

    #[test]
    fn decide_action_enforces_exact_reset_for_free_and_excludes_paid_buttons() {
        let obs = PageObservation {
            url: DEFAULT_CLAUDE_USAGE_URL.to_string(),
            ready_state: "complete".to_string(),
            hydrated: true,
            signed_in_email: Some("alice@example.com".to_string()),
            is_login_page: false,
            is_challenge_page: false,
            candidates: vec![
                CandidateControl {
                    text: "Upgrade plan".to_string(),
                    selector: "[data-vapor-reset-id=\"vapor-reset-0\"]".to_string(),
                    tag_name: "button".to_string(),
                    disabled: false,
                    visible: true,
                },
                CandidateControl {
                    text: "Buy extra usage".to_string(),
                    selector: "[data-vapor-reset-id=\"vapor-reset-1\"]".to_string(),
                    tag_name: "button".to_string(),
                    disabled: false,
                    visible: true,
                },
            ],
            page_text_sample: None,
        };
        assert!(matches!(
            decide_action(&obs, Some("alice@example.com")),
            InspectionDecision::NotOffered { .. }
        ));

        let mut offer_obs = obs.clone();
        offer_obs.candidates.push(CandidateControl {
            text: "  Reset   for  Free ".to_string(),
            selector: "[data-vapor-reset-id=\"vapor-reset-2\"]".to_string(),
            tag_name: "button".to_string(),
            disabled: false,
            visible: true,
        });
        assert_eq!(
            decide_action(&offer_obs, Some("alice@example.com")),
            InspectionDecision::Click {
                selector: "[data-vapor-reset-id=\"vapor-reset-2\"]".to_string(),
            }
        );

        // Wrong email must refuse to click even when offer is present.
        assert!(matches!(
            decide_action(&offer_obs, Some("bob@example.com")),
            InspectionDecision::NotClaimed { .. }
        ));

        // Cloudflare / anti-bot challenge must never be misclassified as NotOffered.
        let mut challenge_obs = obs.clone();
        challenge_obs.is_challenge_page = true;
        assert!(matches!(
            decide_action(&challenge_obs, None),
            InspectionDecision::NotClaimed { ref reason } if reason.contains("verification")
        ));

        // Unexpected redirect away from /settings/usage must not be misclassified as NotOffered.
        let mut redirect_obs = obs.clone();
        redirect_obs.url = "https://claude.ai/onboarding".to_string();
        assert!(matches!(
            decide_action(&redirect_obs, None),
            InspectionDecision::NotClaimed { ref reason } if reason.contains("redirected away")
        ));
    }

    #[test]
    fn check_returns_not_connected_without_opening_tab() {
        let mock = MockBrowser::new(vec!["default"], json!({}));
        let outcome = check_claude_reset_with_transport(
            &mock,
            "claude:benzguo",
            None,
            Duration::from_secs(3),
        );
        assert_eq!(outcome, ClaudeResetCheckOutcome::NotConnected);
        assert_eq!(*mock.opened.lock().unwrap(), 0);
    }

    #[test]
    fn check_verifies_offer_and_closes_tab() {
        let obs = json!({
            "url": DEFAULT_CLAUDE_USAGE_URL,
            "readyState": "complete",
            "hydrated": true,
            "signedInEmail": "benzguo@gmail.com",
            "isLoginPage": false,
            "candidates": [
                {
                    "text": "Reset for free",
                    "selector": "[data-vapor-reset-id=\"vapor-reset-0\"]",
                    "tagName": "button",
                    "disabled": false,
                    "visible": true
                }
            ]
        });
        let mock = MockBrowser::new(vec!["claude:benzguo"], obs);
        let outcome = check_claude_reset_with_transport(
            &mock,
            "claude:benzguo",
            Some("benzguo@gmail.com"),
            Duration::from_secs(5),
        );
        assert!(outcome.is_offer_ready());
        assert_eq!(*mock.opened.lock().unwrap(), 1);
        assert_eq!(*mock.closed.lock().unwrap(), 1);
    }

    #[test]
    fn claim_persists_journal_before_click_and_blocks_duplicate_window() {
        let obs = json!({
            "url": DEFAULT_CLAUDE_USAGE_URL,
            "readyState": "complete",
            "hydrated": true,
            "signedInEmail": "benzguo@gmail.com",
            "isLoginPage": false,
            "candidates": [
                {
                    "text": "Reset for free",
                    "selector": "[data-vapor-reset-id=\"vapor-reset-0\"]",
                    "tagName": "button",
                    "disabled": false,
                    "visible": true
                }
            ]
        });
        let mock = MockBrowser::new(vec!["claude:benzguo"], obs);

        let dir =
            std::env::temp_dir().join(format!("vapor-claude-reset-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let journal = dir.join("claude-resets.json");
        let _ = fs::remove_file(&journal);

        let started = mock.now();
        let first = claim_claude_reset_with_transport(
            &mock,
            "claude:benzguo",
            Some("benzguo@gmail.com"),
            "1796698740",
            &journal,
            1_796_538_905,
            Duration::from_secs(10),
        );
        assert_eq!(first.status, ClaimResetStatus::Submitted);
        assert_eq!(
            mock.now().duration_since(started),
            CONFIRM_WAIT + POST_CLICK_FLUSH
        );
        assert_eq!(*mock.clicks.lock().unwrap(), 1);
        assert_eq!(*mock.closed.lock().unwrap(), 1);

        // Second attempt in the same weekly window must be blocked by the journal without clicking.
        let second = claim_claude_reset_with_transport(
            &mock,
            "claude:benzguo",
            Some("benzguo@gmail.com"),
            "1796698740",
            &journal,
            1_796_538_910,
            Duration::from_secs(10),
        );
        assert_eq!(second.status, ClaimResetStatus::NotClaimed);
        assert_eq!(*mock.clicks.lock().unwrap(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
