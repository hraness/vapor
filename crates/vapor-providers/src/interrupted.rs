//! Turns that a provider dropped, and when to ask again.
//!
//! A turn that dies on a provider failure stays stopped until somebody asks again: the CLI
//! shows its error above an empty prompt and waits. This module reads the provider's own
//! record of the failure, never the screen, and decides whether typing [`CONTINUE_PROMPT`]
//! is the right answer.
//!
//! Only failures that asking again can get past count as [`FailureKind::Transient`]: a lost
//! or timed-out connection, a failing or overloaded server, a server that held requests back
//! for a moment, a computer that slept. A usage limit is reported as
//! [`FailureKind::UsageLimit`] and is never continued here. Every other failure (a rejected
//! request, a sign-in problem, a blocked network, a cancelled turn) is not reported at all.
//! A failure also stops being reported the moment anything follows it in the conversation,
//! so an interrupt, a typed message or a queued one always wins.
//!
//! # Wiring
//!
//! The parsers are pure functions over the end of a transcript. The caller:
//!
//! 1. locates the transcript that belongs to the terminal's own conversation and reads its
//!    end with [`read_tail`] ([`DEFAULT_TAIL_BYTES`] is enough);
//! 2. passes the text to [`claude_turn_failure`], [`codex_turn_failure`] or
//!    [`antigravity_turn_failure`];
//! 3. asks [`ContinuationPolicy::decide`] what to do with a reported failure;
//! 4. on [`ContinuationDecision::Continue`], reads the transcript once more, confirms the
//!    failure's [`TurnFailure::id`] is unchanged and the prompt is idle and empty, types
//!    [`CONTINUE_PROMPT`] with its submit key, and appends the time to the session's list of
//!    automatic continuations.
//!
//! That list is how one failure gets one answer: a continuation typed at or after a failure
//! was recorded settles it, and `decide` leaves it to the person from then on. A caller that
//! could not type anything simply records nothing and is asked again on its next read.
//!
//! Nothing here reads credentials, and no message text leaves a parser: a failure's
//! [`TurnFailure::summary`] is built from the record's classified fields only.

use crate::antigravity::{QUOTA_ERROR_PATTERNS, parse_rfc3339_to_unix_secs};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// The sentence typed to continue a turn that the provider dropped.
pub const CONTINUE_PROMPT: &str = "Continue the interrupted turn from the last confirmed result. Check completed work before repeating any action.";

/// How much of a transcript's end [`read_tail`] needs for the parsers here.
pub const DEFAULT_TAIL_BYTES: usize = 512 * 1024;

/// The first retry waits this long after the failure. Each further failure of the
/// conversation within the window doubles the wait, up to the longest.
const FIRST_WAIT_MS: u64 = 15_000;
const LONGEST_WAIT_MS: u64 = 30 * 60_000;
/// Failures count toward the wait for this long, and an older failure is left to the person.
const WINDOW_MS: u64 = 6 * 3_600_000;
/// The most failures a window holds before another retry.
const MOST_FAILURES: u32 = 12;

/// What kind of failure ended the latest turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// Asking again can get past it.
    Transient,
    /// The account is out of usage. Asking again before it renews only fails again.
    UsageLimit,
}

/// The failure a conversation's latest turn ended on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFailure {
    /// Stable identity of this failure record (same record → same id across re-reads).
    pub id: String,
    pub kind: FailureKind,
    /// When the failure was recorded, epoch milliseconds (0 if the record has no timestamp).
    pub at_ms: u64,
    /// Short human-readable cause for UI/logs, e.g. "API overloaded (529)". Built from the
    /// record's classified fields, never its message text: single line, at most 120 chars.
    pub summary: String,
    /// The transient failures the transcript text holds in the six hours up to this one,
    /// this one included. Always 1 for a Claude or Codex usage limit.
    pub recent: u32,
}

/// A record's time in epoch milliseconds, from its RFC 3339 timestamp.
fn record_ms(timestamp: &Value) -> Option<u64> {
    let timestamp = timestamp.as_str().filter(|stamp| stamp.is_ascii())?;
    let secs = parse_rfc3339_to_unix_secs(timestamp)?;
    let mut ms = 0;
    if let Some(fraction) = timestamp.as_bytes()[19..].strip_prefix(b".") {
        let digits = fraction.iter().take_while(|b| b.is_ascii_digit()).take(3);
        for (digit, scale) in digits.zip([100, 10, 1]) {
            ms += u64::from(digit - b'0') * scale;
        }
    }
    secs.checked_mul(1000)?.checked_add(ms)
}

/// A failure's identity: its record's timestamp as written, with whatever else tells two
/// records of one instant apart. A record without a timestamp is identified by its line.
fn failure_id(provider: &str, timestamp: &Value, extra: &[u8], line: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(provider.as_bytes());
    match timestamp.as_str() {
        Some(timestamp) => {
            digest.update(b"\0at\0");
            digest.update(timestamp.as_bytes());
            digest.update(b"\0");
            digest.update(extra);
        }
        None => {
            digest.update(b"\0line\0");
            digest.update(line.trim().as_bytes());
        }
    }
    let mut id = String::with_capacity(64);
    for byte in digest.finalize() {
        use std::fmt::Write as _;
        let _ = write!(&mut id, "{byte:02x}");
    }
    id
}

/// A cause with the server's status, when the record has one.
fn with_status(cause: &str, status: &Value) -> String {
    match status.as_u64() {
        Some(code) => format!("{cause} ({code})"),
        None => cause.to_owned(),
    }
}

/// A server status that asking again can get past: none, or a server error.
fn server_status(status: &Value) -> bool {
    status.is_null() || status.as_u64().is_some_and(|code| code >= 500)
}

/// The kinds Claude gives a failed request that asking again can get past: the connection was
/// lost or never made, the request timed out, the response stopped or never came, the
/// computer slept, or the answer arrived empty or in a form the client could not read.
fn claude_transient_kind(kind: &Value) -> bool {
    matches!(
        kind.as_str(),
        Some(
            "connection_failed"
                | "no_response"
                | "request_timeout"
                | "stream_idle_timeout"
                | "computer_slept"
                | "empty_completion"
                | "unexpected_response"
        )
    )
}

/// The words of Claude's record of a failed request. The notice that the server sheds a
/// model's load has no kind of its own, and a limit's reset time is only in the words.
fn claude_error_words(row: &Value) -> impl Iterator<Item = &str> {
    let content = &row["message"]["content"];
    let blocks = content.as_array().into_iter().flatten();
    (content.as_str().into_iter()).chain(blocks.filter_map(|block| block["text"].as_str()))
}

/// Whether the words of a failed request name a limit: how much is left, or when it resets.
fn claude_limit_words(row: &Value) -> bool {
    claude_error_words(row)
        .any(|words| words.contains("limit reached") || words.contains("resets "))
}

fn claude_high_load(row: &Value) -> bool {
    claude_error_words(row).any(|words| words.contains(" is experiencing high load"))
}

fn claude_failed(row: &Value) -> bool {
    row["type"] == "assistant" && row["isApiErrorMessage"] == true
}

/// Whether Claude's record of a failed request names a failure that asking again can get
/// past: the server failed, was overloaded or never answered, the connection was lost, or the
/// server held requests back for a moment.
fn claude_transient(row: &Value) -> bool {
    if !claude_failed(row) {
        return false;
    }
    // An error code names a cause of the server's own, such as a spend limit or a refused
    // policy, that asking again doesn't get past.
    if !row["apiErrorCode"].is_null() {
        return false;
    }
    let (kind, status) = (&row["apiError"], &row["apiErrorStatus"]);
    match row["error"].as_str() {
        Some("server_error" | "overloaded") => {
            (kind.is_null() || claude_transient_kind(kind)) && server_status(status)
        }
        // A stream that went quiet or a response the client couldn't read can end without a
        // server's answer to classify it. Its kind still says what happened.
        Some("unknown") => claude_transient_kind(kind) && server_status(status),
        // A 429 that the client calls a moment's hold, or the server shedding a model's
        // load. The client can mark a 429 it can't place as transient, a spend limit among
        // them, and a usage limit can come without its kind, so quota figures or a reset
        // time rule it out.
        Some("rate_limit") => {
            kind.is_null()
                && row["quotaLimits"].is_null()
                && !claude_limit_words(row)
                && (row["apiErrorIsTransient"] == true && (status.is_null() || status == 429)
                    || claude_high_load(row))
        }
        _ => false,
    }
}

/// Whether Claude's record of a failed request says the account is out of usage: the limit's
/// own kind, its quota figures, or its reset time.
fn claude_usage_limit(row: &Value) -> bool {
    claude_failed(row)
        && row["error"] == "rate_limit"
        && (row["apiError"] == "usage_limit_reached"
            || !row["quotaLimits"].is_null()
            || claude_limit_words(row))
}

fn claude_summary(row: &Value, kind: FailureKind) -> String {
    if kind == FailureKind::UsageLimit {
        return "Claude usage limit reached".to_owned();
    }
    let cause = match (row["error"].as_str(), row["apiError"].as_str()) {
        (Some("rate_limit"), _) if claude_high_load(row) => "Model under high load",
        (Some("rate_limit"), _) => "API temporarily limiting requests",
        (_, Some("connection_failed")) => "Connection to the API failed",
        (_, Some("no_response")) => "No response from the API",
        (_, Some("request_timeout")) => "API request timed out",
        (_, Some("stream_idle_timeout")) => "API stream went idle",
        (_, Some("computer_slept")) => "Computer slept during the request",
        (_, Some("empty_completion")) => "API returned an empty response",
        (_, Some("unexpected_response")) => "Unexpected API response",
        (Some("overloaded"), _) => "API overloaded",
        _ => "API server error",
    };
    with_status(cause, &row["apiErrorStatus"])
}

/// Latest unresolved failure at the end of a Claude transcript, if the turn ended on one.
///
/// `transcript_tail` is the end of the conversation's JSONL file. It may begin mid-file, and
/// a last line that is still being written (no line feed yet) means nothing is reported until
/// it is complete.
///
/// The failure is the latest `assistant` row with `isApiErrorMessage`. Rows of helper agents
/// (`isSidechain`, `agentId`), the client's own notes on the ended turn (`system` rows of
/// subtype `turn_duration`, `stop_hook_summary`, `away_summary`) and its bookkeeping rows
/// may follow it. Any other `user`, `assistant`, `attachment`, `system` or `queue-operation`
/// row answers the failure, and nothing is reported.
///
/// Rows are not matched against a session id, so the caller must pass the transcript of the
/// terminal's own conversation, and [`ContinuationPolicy::decide`] must be told when that
/// terminal's client started: a failure copied in from a resumed conversation is not this
/// client's to answer.
pub fn claude_turn_failure(transcript_tail: &str) -> Option<TurnFailure> {
    let mut latest: Option<TurnFailure> = None;
    for line in transcript_tail.strip_suffix('\n')?.rsplit('\n') {
        // The first record of a tail can be cut short. Nothing before it is read.
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            break;
        };
        if row["isSidechain"] == true || !row["agentId"].is_null() {
            continue;
        }
        if let Some(latest) = &mut latest {
            if claude_transient(&row)
                && let Some(at_ms) = record_ms(&row["timestamp"])
            {
                if latest.at_ms.saturating_sub(at_ms) >= WINDOW_MS {
                    break;
                }
                latest.recent = latest.recent.saturating_add(1);
            }
            continue;
        }
        match row["type"].as_str() {
            Some("assistant") if claude_failed(&row) => {
                let kind = if claude_transient(&row) {
                    FailureKind::Transient
                } else if claude_usage_limit(&row) {
                    FailureKind::UsageLimit
                } else {
                    return None;
                };
                let failure = TurnFailure {
                    id: failure_id("claude", &row["timestamp"], &[], line),
                    kind,
                    at_ms: record_ms(&row["timestamp"]).unwrap_or(0),
                    summary: claude_summary(&row, kind),
                    recent: 1,
                };
                if kind == FailureKind::UsageLimit {
                    return Some(failure);
                }
                latest = Some(failure);
            }
            // The client's own notes on the turn that ended.
            Some("system")
                if matches!(
                    row["subtype"].as_str(),
                    Some("turn_duration" | "stop_hook_summary" | "away_summary")
                ) => {}
            // Anything else in the conversation answers the failure: a typed or queued
            // message, a command, an attachment, a reply, a compaction.
            Some("user" | "assistant" | "attachment" | "system" | "queue-operation") => {
                return None;
            }
            _ => {}
        }
    }
    latest
}

/// Whether a Codex turn's error names a failure that asking again can get past: the
/// connection or its stream was lost, the server failed or was overloaded, or Codex used up
/// its own retries on such a failure.
fn codex_transient(error: &Value) -> bool {
    match &error["codex_error_info"] {
        Value::String(kind) => match kind.as_str() {
            "server_overloaded" | "internal_server_error" => true,
            // Current Codex names a dropped stream only in its message.
            "other" => error["message"].as_str().is_some_and(|message| {
                message.starts_with("stream disconnected before completion")
            }),
            _ => false,
        },
        Value::Object(kinds) if kinds.len() == 1 => kinds.iter().any(|(kind, detail)| {
            matches!(
                kind.as_str(),
                "http_connection_failed"
                    | "response_stream_connection_failed"
                    | "response_stream_disconnected"
                    | "response_too_many_failed_attempts"
            ) && server_status(&detail["http_status_code"])
        }),
        _ => false,
    }
}

fn codex_usage_limit(error: &Value) -> bool {
    error["codex_error_info"] == "usage_limit_exceeded"
}

fn codex_summary(error: &Value) -> String {
    match &error["codex_error_info"] {
        Value::String(kind) => match kind.as_str() {
            "usage_limit_exceeded" => "Codex usage limit reached",
            "server_overloaded" => "Codex server overloaded",
            "internal_server_error" => "Codex internal server error",
            _ => "Codex stream disconnected before completion",
        }
        .to_owned(),
        Value::Object(kinds) => match kinds.iter().next() {
            Some((kind, detail)) => {
                let cause = match kind.as_str() {
                    "http_connection_failed" => "Codex connection failed",
                    "response_stream_connection_failed" => {
                        "Codex response stream failed to connect"
                    }
                    "response_stream_disconnected" => "Codex response stream disconnected",
                    _ => "Codex gave up after repeated failed attempts",
                };
                with_status(cause, &detail["http_status_code"])
            }
            None => "Codex turn failed".to_owned(),
        },
        _ => "Codex turn failed".to_owned(),
    }
}

/// Latest unresolved failure at the end of a Codex rollout, if the turn ended on one.
///
/// Only `event_msg` rows say anything about the turn. The failure is the `error` of the
/// latest `task_complete`, or a bare `error` event that an empty `task_complete` follows (an
/// older Codex records it that way). A later `task_started`, `turn_started`, `turn_aborted`
/// or `user_message`, or a `task_complete` that replied, answers it. A `stream_error` is
/// Codex reconnecting, not a failed turn.
///
/// A usage limit (`usage_limit_exceeded`) is reported as [`FailureKind::UsageLimit`], also
/// when its bare `error` event is the last word so far. `rollout_tail` may begin mid-file;
/// a last line that is still being written means nothing is reported.
pub fn codex_turn_failure(rollout_tail: &str) -> Option<TurnFailure> {
    let mut latest: Option<TurnFailure> = None;
    // An older Codex records the error first and then completes the turn without one.
    let mut bare_completion = false;
    // An error that no completion followed came after whatever is found before it.
    let mut loose_error = false;
    let lines = rollout_tail.split('\n').rev();
    for line in lines.filter(|line| !line.trim().is_empty()) {
        // The first record of a tail can be cut short. Nothing before it is read.
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            break;
        };
        if row["type"] != "event_msg" {
            continue;
        }
        let event = &row["payload"];
        let error = match event["type"].as_str() {
            Some("task_started" | "turn_started" | "turn_aborted" | "user_message") => {
                // A turn that started after the latest failure answered it.
                latest.as_ref()?;
                bare_completion = false;
                continue;
            }
            Some("task_complete") => {
                if latest.is_none() && bare_completion {
                    return None;
                }
                if event["error"].is_null() {
                    let replied = event["last_agent_message"]
                        .as_str()
                        .is_some_and(|reply| !reply.is_empty());
                    if latest.is_none() && replied {
                        return None;
                    }
                    bare_completion = !replied;
                    continue;
                }
                &event["error"]
            }
            Some("error") if bare_completion => event,
            Some("error") if latest.is_none() && !loose_error && codex_usage_limit(event) => event,
            Some("error") => {
                loose_error = true;
                continue;
            }
            _ => continue,
        };
        bare_completion = false;
        let at_ms = record_ms(&row["timestamp"]);
        let Some(latest) = &mut latest else {
            let kind = if codex_transient(error) {
                FailureKind::Transient
            } else if codex_usage_limit(error) && !loose_error {
                FailureKind::UsageLimit
            } else {
                return None;
            };
            let failure = TurnFailure {
                id: failure_id("codex", &row["timestamp"], &[], line),
                kind,
                at_ms: at_ms.unwrap_or(0),
                summary: codex_summary(error),
                recent: 1,
            };
            if kind == FailureKind::UsageLimit {
                return Some(failure);
            }
            latest = Some(failure);
            continue;
        };
        if let Some(at_ms) = at_ms {
            if latest.at_ms.saturating_sub(at_ms) >= WINDOW_MS {
                break;
            }
            if codex_transient(error) {
                latest.recent = latest.recent.saturating_add(1);
            }
        }
    }
    latest
}

/// Antigravity says a dropped stream at the start of its error. Its other causes can come
/// anywhere in it.
const AGY_STREAM_INTERRUPTED: &str = "the stream was interrupted.";
const AGY_TRANSIENT_CAUSES: &[(&str, &str)] = &[
    (
        "unavailable (code 503)",
        "Antigravity service unavailable (503)",
    ),
    ("internal (code 500)", "Antigravity internal error (500)"),
    ("deadline exceeded", "Antigravity deadline exceeded"),
    ("connection reset by peer", "Antigravity connection reset"),
    ("stream idle timeout", "Antigravity stream went idle"),
];

/// The service may checkpoint after a turn. A checkpoint says nothing about it.
fn agy_checkpoint(step: &Value) -> bool {
    step["type"] == "CHECKPOINT" && step["source"] == "SYSTEM" && step["status"] == "DONE"
}

/// What an Antigravity step says went wrong, when it is the service's own finished error.
fn agy_cause(step: &Value) -> Option<(FailureKind, &'static str)> {
    if step["type"] != "ERROR_MESSAGE" || step["source"] != "SYSTEM" || step["status"] != "DONE" {
        return None;
    }
    // The error field belongs to the provider. Planner, tool and command output and echoed
    // prompts may contain any of the same words and never take part.
    let message = step["error"].as_str()?.to_ascii_lowercase();
    if QUOTA_ERROR_PATTERNS.iter().any(|s| message.contains(s)) {
        return Some((FailureKind::UsageLimit, "Antigravity usage limit reached"));
    }
    if message.starts_with(AGY_STREAM_INTERRUPTED) {
        return Some((FailureKind::Transient, "Antigravity stream interrupted"));
    }
    AGY_TRANSIENT_CAUSES
        .iter()
        .find(|(words, _)| message.contains(words))
        .map(|(_, summary)| (FailureKind::Transient, *summary))
}

/// Latest unresolved failure at the end of an Antigravity steps file, if the turn ended on
/// one.
///
/// The failure is the last step, checkpoints aside, when it is the service's own finished
/// error (`type` `ERROR_MESSAGE`, `source` `SYSTEM`, `status` `DONE`) and its `error` names
/// a cause: a dropped stream, an unavailable or failing service, a deadline or an idle
/// stream is [`FailureKind::Transient`], and a used-up quota is
/// [`FailureKind::UsageLimit`]. Any other error (access or permission denied, a failed
/// sign-in, a cancelled turn) and any other later step, an unrecognized one included, means
/// nothing is reported.
///
/// `steps_text` is the end of the conversation's `transcript.jsonl`. Its timestamps can have
/// only second resolution, so the step's index is part of the failure's identity.
pub fn antigravity_turn_failure(steps_text: &str) -> Option<TurnFailure> {
    let mut lines = steps_text
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty());
    let mut failure = loop {
        let line = lines.next()?;
        let step: Value = serde_json::from_str(line).ok()?;
        if !step.is_object() {
            return None;
        }
        if agy_checkpoint(&step) {
            continue;
        }
        let (kind, summary) = agy_cause(&step)?;
        let index = step["step_index"].as_u64().map(u64::to_be_bytes);
        let index = index.as_ref().map_or(&[][..], |index| &index[..]);
        break TurnFailure {
            id: failure_id("antigravity", &step["created_at"], index, line),
            kind,
            at_ms: record_ms(&step["created_at"]).unwrap_or(0),
            summary: summary.to_owned(),
            recent: 1,
        };
    };
    for line in lines {
        let Ok(step) = serde_json::from_str::<Value>(line) else {
            break;
        };
        let Some(at_ms) = record_ms(&step["created_at"]) else {
            break;
        };
        if at_ms > failure.at_ms || failure.at_ms - at_ms >= WINDOW_MS {
            break;
        }
        if agy_cause(&step).is_some_and(|(kind, _)| kind == failure.kind) {
            failure.recent = failure.recent.saturating_add(1);
        }
    }
    Some(failure)
}

/// Reads at most `max_bytes` from the end of `path`, dropping a leading partial line.
///
/// A tail that begins mid-file starts at the first line that begins inside it, so its first
/// line is always whole. Its last line is returned as written, complete or not: the parsers
/// treat an unfinished one as "not yet". Only a regular file is read, and a link is not
/// followed. Bytes that are not UTF-8 are replaced rather than refused.
pub fn read_tail(path: &Path, max_bytes: usize) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "transcript is not a regular file",
        ));
    }
    let mut file = fs::File::open(path)?;
    let max_bytes = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let start = file.metadata()?.len().saturating_sub(max_bytes);
    let mut bytes = Vec::new();
    if start == 0 {
        file.take(max_bytes).read_to_end(&mut bytes)?;
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    // One byte earlier, so a tail that begins exactly at a line's start keeps that line.
    file.seek(SeekFrom::Start(start - 1))?;
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    let whole = match bytes.iter().position(|byte| *byte == b'\n') {
        Some(end) => &bytes[end + 1..],
        None => &[],
    };
    Ok(String::from_utf8_lossy(whole).into_owned())
}

/// When a dropped turn is asked again, and when it is left alone.
///
/// The default waits 15 seconds after a conversation's first failure and doubles the wait
/// with each further failure in six hours, up to 30 minutes. A conversation with more than
/// 12 failures in six hours, and a failure older than six hours, is left to the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinuationPolicy {
    /// How long the first retry waits after the failure.
    pub first_wait_ms: u64,
    /// The longest any retry waits.
    pub longest_wait_ms: u64,
    /// How long a failure counts toward the wait. An older failure is left to the person.
    pub window_ms: u64,
    /// The most failures a window holds before another retry.
    pub most_failures: u32,
}

impl Default for ContinuationPolicy {
    fn default() -> Self {
        Self {
            first_wait_ms: FIRST_WAIT_MS,
            longest_wait_ms: LONGEST_WAIT_MS,
            window_ms: WINDOW_MS,
            most_failures: MOST_FAILURES,
        }
    }
}

/// What to do about a failure now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationDecision {
    /// Too soon. Ask again at this time, epoch milliseconds.
    WaitUntil(u64),
    /// Type [`CONTINUE_PROMPT`] now.
    Continue,
    /// Do not type anything for this failure. The reason is for logs and UI.
    LeaveToPerson(&'static str),
}

const USAGE_LIMIT: &str = "the turn stopped at a usage limit";
const NO_TIMESTAMP: &str = "the failure has no readable time";
const NOT_THIS_SESSION: &str = "the failure is from before this session started";
const AHEAD_OF_CLOCK: &str = "the failure is stamped ahead of the clock";
const TYPED_SINCE: &str = "somebody typed after the failure";
const ALREADY_CONTINUED: &str = "the failure was already continued once";
const TOO_OLD: &str = "the failure is older than the retry window";
/// The [`ContinuationDecision::LeaveToPerson`] reason given once a conversation has failed
/// more often than the policy retries: the point at which a person should be told.
pub const TOO_MANY: &str = "the conversation failed too many times in the retry window";

impl ContinuationPolicy {
    /// What to do now about `failure`, the latest failure a parser reported.
    ///
    /// - `session_started_at_ms`: when this terminal's client started. A failure recorded at
    ///   or before it came with a resumed or copied conversation and is left alone. Pass 0
    ///   only when the transcript cannot hold another client's records.
    /// - `attempted_at_ms`: when automatic continuations were typed in this session, in any
    ///   order. One typed at or after the failure settles it, so each failure is continued
    ///   at most once. The ones inside the window also count as failures of the
    ///   conversation, in case the transcript text no longer holds them all.
    /// - `last_typed_at_ms`: when the person last typed in this terminal. Typing at or after
    ///   the failure makes it theirs for good.
    /// - `now_ms`: the current time.
    ///
    /// The decision is a pure function of its inputs. A `WaitUntil` or a "too many failures"
    /// answer can change on a later call, as time passes and old failures leave the window.
    pub fn decide(
        &self,
        failure: &TurnFailure,
        session_started_at_ms: u64,
        attempted_at_ms: &[u64],
        last_typed_at_ms: Option<u64>,
        now_ms: u64,
    ) -> ContinuationDecision {
        use ContinuationDecision::{Continue, LeaveToPerson, WaitUntil};
        let at_ms = failure.at_ms;
        if failure.kind != FailureKind::Transient {
            return LeaveToPerson(USAGE_LIMIT);
        }
        if at_ms == 0 {
            return LeaveToPerson(NO_TIMESTAMP);
        }
        if at_ms <= session_started_at_ms {
            return LeaveToPerson(NOT_THIS_SESSION);
        }
        if at_ms > now_ms {
            return LeaveToPerson(AHEAD_OF_CLOCK);
        }
        if last_typed_at_ms.is_some_and(|typed| typed >= at_ms) {
            return LeaveToPerson(TYPED_SINCE);
        }
        if attempted_at_ms.iter().any(|attempt| *attempt >= at_ms) {
            return LeaveToPerson(ALREADY_CONTINUED);
        }
        if now_ms - at_ms >= self.window_ms {
            return LeaveToPerson(TOO_OLD);
        }
        let answered = attempted_at_ms
            .iter()
            .filter(|attempt| now_ms.saturating_sub(**attempt) < self.window_ms)
            .count();
        let answered = u32::try_from(answered).unwrap_or(u32::MAX);
        let recent = failure.recent.max(answered.saturating_add(1));
        if recent > self.most_failures {
            return LeaveToPerson(TOO_MANY);
        }
        let doublings = recent.saturating_sub(1).min(16);
        let wait = self
            .first_wait_ms
            .saturating_mul(1 << doublings)
            .min(self.longest_wait_ms);
        let due = at_ms.saturating_add(wait);
        if now_ms >= due {
            Continue
        } else {
            WaitUntil(due)
        }
    }
}

#[cfg(test)]
mod tests;
