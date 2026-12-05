use super::*;
use proptest::prelude::*;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// 2027-01-15T00:00:00Z.
const DAY_MS: u64 = 1_799_971_200_000;
/// Noon that day. Every fixture row is stamped within the day.
const NOW_MS: u64 = DAY_MS + 12 * 3_600_000;

fn stamp(at_ms: u64) -> String {
    let of_day = at_ms - DAY_MS;
    assert!(of_day < 86_400_000);
    format!(
        "2027-01-15T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1000 % 60,
        of_day % 1000
    )
}

fn lines(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

/// The count of a transient failure, and nothing for any other outcome.
fn transient(failure: Option<TurnFailure>) -> Option<u32> {
    failure
        .filter(|failure| failure.kind == FailureKind::Transient)
        .map(|failure| failure.recent)
}

fn kind(failure: Option<TurnFailure>) -> Option<FailureKind> {
    failure.map(|failure| failure.kind)
}

fn well_formed(failure: &TurnFailure) {
    assert_eq!(failure.id.len(), 64);
    assert!(failure.id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(
        failure.summary.chars().count() <= 120,
        "{}",
        failure.summary
    );
    assert!(!failure.summary.is_empty());
    assert!(!failure.summary.contains(['\n', '\r']));
    assert!(failure.recent >= 1);
}

#[test]
fn record_times_are_read_to_the_millisecond() {
    let ms = |stamp: &str| record_ms(&json!(stamp));
    assert_eq!(ms("2001-09-09T01:46:40Z"), Some(1_000_000_000_000));
    assert_eq!(ms("2033-05-18T03:33:20.123Z"), Some(2_000_000_000_123));
    assert_eq!(ms("2033-05-18T03:33:20.123456Z"), Some(2_000_000_000_123));
    assert_eq!(ms("2033-05-18T05:33:20.5+02:00"), Some(2_000_000_000_500));
    assert_eq!(ms("2033-05-17T22:33:20-05:00"), Some(2_000_000_000_000));
    assert_eq!(ms(&stamp(NOW_MS)), Some(NOW_MS));
    assert_eq!(ms(&stamp(NOW_MS - 5_007)), Some(NOW_MS - 5_007));
    for unreadable in ["", "yesterday", "2033-05-18", "2033-05-18T03:33:20"] {
        assert_eq!(ms(unreadable), None, "{unreadable}");
    }
    // Twenty bytes whose seconds are one wide character.
    assert_eq!(ms("2026-01-01T00:00:\u{20ac}"), None);
    assert_eq!(record_ms(&json!(1_800_000_000)), None);
    assert_eq!(record_ms(&Value::Null), None);
}

// ---------------------------------------------------------------------------------------
// Codex
// ---------------------------------------------------------------------------------------

fn codex(ago_ms: u64, payload: Value) -> Value {
    json!({"type":"event_msg","timestamp":stamp(NOW_MS - ago_ms),"payload":payload})
}

fn started(ago_ms: u64) -> Value {
    codex(ago_ms, json!({"type":"task_started"}))
}

fn failed(ago_ms: u64, info: Value) -> Value {
    codex(
        ago_ms,
        json!({"type":"task_complete","last_agent_message":null,
               "error":{"message":"stream disconnected before completion: error sending request","codex_error_info":info}}),
    )
}

fn codex_recent(rows: &[Value]) -> Option<u32> {
    transient(codex_turn_failure(&lines(rows)))
}

#[test]
fn codex_failures_that_asking_again_can_get_past() {
    for info in [
        json!("server_overloaded"),
        json!("internal_server_error"),
        json!("other"),
        json!({"http_connection_failed":{"http_status_code":null}}),
        json!({"response_stream_connection_failed":{"http_status_code":503}}),
        json!({"response_stream_disconnected":{"http_status_code":null}}),
        json!({"response_too_many_failed_attempts":{"http_status_code":500}}),
    ] {
        let failure = codex_turn_failure(&lines(&[started(9_000), failed(5_000, info.clone())]))
            .unwrap_or_else(|| panic!("{info}"));
        assert_eq!(failure.kind, FailureKind::Transient, "{info}");
        assert_eq!(failure.recent, 1, "{info}");
        assert_eq!(failure.at_ms, NOW_MS - 5_000, "{info}");
        well_formed(&failure);
    }
    for info in [
        json!("context_window_exceeded"),
        json!("unauthorized"),
        json!("bad_request"),
        json!({"http_connection_failed":{"http_status_code":401}}),
        json!({"response_stream_connection_failed":{"http_status_code":429}}),
        json!({"unknown_kind":{"http_status_code":null}}),
        json!({"http_connection_failed":{},"response_stream_disconnected":{}}),
        Value::Null,
    ] {
        assert_eq!(
            codex_turn_failure(&lines(&[started(9_000), failed(5_000, info.clone())])),
            None,
            "{info}"
        );
    }
    // Current Codex names a dropped stream only in its message.
    let other = |message: &str| {
        codex(
            5_000,
            json!({"type":"task_complete","error":{"message":message,"codex_error_info":"other"}}),
        )
    };
    assert_eq!(
        codex_recent(&[other("stream disconnected before completion: reset")]),
        Some(1)
    );
    assert_eq!(
        codex_turn_failure(&lines(&[other("the model refused this request")])),
        None
    );
}

#[test]
fn codex_summaries_name_the_cause_and_its_status() {
    let summary = |info: Value| {
        codex_turn_failure(&lines(&[failed(5_000, info)]))
            .unwrap()
            .summary
    };
    assert_eq!(
        summary(json!("server_overloaded")),
        "Codex server overloaded"
    );
    assert_eq!(
        summary(json!({"http_connection_failed":{"http_status_code":503}})),
        "Codex connection failed (503)"
    );
    assert_eq!(
        summary(json!({"response_stream_disconnected":{"http_status_code":null}})),
        "Codex response stream disconnected"
    );
    assert_eq!(
        summary(json!("usage_limit_exceeded")),
        "Codex usage limit reached"
    );
}

#[test]
fn a_codex_usage_limit_is_never_transient() {
    let limit = failed(5_000, json!("usage_limit_exceeded"));
    let failure = codex_turn_failure(&lines(&[started(9_000), limit.clone()])).unwrap();
    assert_eq!(failure.kind, FailureKind::UsageLimit);
    assert_eq!(failure.at_ms, NOW_MS - 5_000);
    assert_eq!(codex_recent(&[started(9_000), limit.clone()]), None);
    // An older Codex records it as an error of its own, with or without a completion yet.
    let bare = codex(
        5_000,
        json!({"type":"error","message":"limit","codex_error_info":"usage_limit_exceeded"}),
    );
    let complete = codex(
        4_000,
        json!({"type":"task_complete","last_agent_message":null,"error":null}),
    );
    assert_eq!(
        kind(codex_turn_failure(&lines(&[started(9_000), bare.clone()]))),
        Some(FailureKind::UsageLimit)
    );
    assert_eq!(
        kind(codex_turn_failure(&lines(&[
            started(9_000),
            bare.clone(),
            complete.clone()
        ]))),
        Some(FailureKind::UsageLimit)
    );
    // A turn that started since, a reply, or a later error of another kind answers it.
    assert_eq!(
        codex_turn_failure(&lines(&[limit.clone(), started(1_000)])),
        None
    );
    let replied = codex(
        1_000,
        json!({"type":"task_complete","last_agent_message":"done","error":null}),
    );
    assert_eq!(codex_turn_failure(&lines(&[limit.clone(), replied])), None);
    let unrelated = codex(1_000, json!({"type":"error","message":"no"}));
    assert_eq!(
        codex_turn_failure(&lines(&[limit.clone(), unrelated.clone()])),
        None
    );
    assert_eq!(codex_turn_failure(&lines(&[bare, unrelated])), None);
    assert_eq!(
        codex_turn_failure(&lines(&[limit, complete.clone(), complete])),
        None
    );
}

#[test]
fn an_older_codex_records_the_error_before_completing_the_turn() {
    let error = codex(
        6_000,
        json!({"type":"error","message":"stream disconnected","codex_error_info":{"response_stream_disconnected":{"http_status_code":null}}}),
    );
    let complete = |reply: Value| {
        codex(
            5_000,
            json!({"type":"task_complete","last_agent_message":reply,"error":null}),
        )
    };
    let failure = codex_turn_failure(&lines(&[
        started(9_000),
        error.clone(),
        complete(Value::Null),
    ]))
    .unwrap();
    assert_eq!(failure.kind, FailureKind::Transient);
    assert_eq!(failure.recent, 1);
    // The failure is keyed by its error record.
    assert_eq!(failure.at_ms, NOW_MS - 6_000);
    assert_eq!(
        failure.id,
        failure_id("codex", &error["timestamp"], &[], "")
    );
    // A turn that replied, or an error that was not the turn's last word, is not a failure.
    assert_eq!(
        codex_turn_failure(&lines(&[
            started(9_000),
            error.clone(),
            complete(json!("done"))
        ])),
        None
    );
    assert_eq!(
        codex_turn_failure(&lines(&[started(9_000), complete(Value::Null)])),
        None
    );
    assert_eq!(codex_turn_failure(&lines(&[started(9_000), error])), None);
    // A stream warning is not a failed turn.
    let warning = codex(
        5_000,
        json!({"type":"stream_error","message":"Reconnecting... 1/5"}),
    );
    assert_eq!(codex_turn_failure(&lines(&[started(9_000), warning])), None);
}

#[test]
fn a_codex_failure_is_reported_only_while_it_is_the_conversations_latest_turn() {
    let failure = failed(5_000, json!("server_overloaded"));
    let settings = codex(4_000, json!({"type":"thread_settings_applied"}));
    let token_count = codex(4_000, json!({"type":"token_count","info":null}));
    assert_eq!(
        codex_recent(&[failure.clone(), settings, token_count]),
        Some(1)
    );
    for next in [
        "task_started",
        "turn_started",
        "turn_aborted",
        "user_message",
    ] {
        assert_eq!(
            codex_turn_failure(&lines(&[
                failure.clone(),
                codex(1_000, json!({"type":next}))
            ])),
            None,
            "{next}"
        );
    }
    let replied = codex(
        1_000,
        json!({"type":"task_complete","last_agent_message":"done","error":null}),
    );
    assert_eq!(
        codex_turn_failure(&lines(&[failure.clone(), replied])),
        None
    );
    // Rows of other kinds say nothing about the turn.
    let item = json!({"type":"response_item","timestamp":stamp(NOW_MS - 1_000),"payload":{}});
    assert_eq!(codex_recent(&[failure.clone(), item]), Some(1));
    // Blank lines between records are not records.
    let spaced = format!("{failure}\n\n\n");
    assert_eq!(transient(codex_turn_failure(&spaced)), Some(1));
    // A record still being written is read once it is complete.
    let unfinished = format!("{}{{\"type\":\"event_msg\",\"payl", lines(&[failure]));
    assert_eq!(codex_turn_failure(&unfinished), None);
    assert_eq!(codex_turn_failure(""), None);
}

#[test]
fn a_codex_failure_without_a_time_is_reported_but_never_due() {
    let mut row = failed(5_000, json!("server_overloaded"));
    row.as_object_mut().unwrap().remove("timestamp");
    let failure = codex_turn_failure(&lines(std::slice::from_ref(&row))).unwrap();
    assert_eq!(failure.at_ms, 0);
    well_formed(&failure);
    // The same record reads as the same failure, and another record as another.
    assert_eq!(
        codex_turn_failure(&lines(std::slice::from_ref(&row)))
            .unwrap()
            .id,
        failure.id
    );
    row["payload"]["error"]["codex_error_info"] = json!("internal_server_error");
    assert_ne!(codex_turn_failure(&lines(&[row])).unwrap().id, failure.id);
    assert_eq!(
        ContinuationPolicy::default().decide(&failure, 0, &[], None, NOW_MS),
        ContinuationDecision::LeaveToPerson(NO_TIMESTAMP)
    );
}

#[test]
fn codex_failures_within_the_window_are_counted() {
    let overloaded = json!("server_overloaded");
    let replied = |ago_ms| {
        codex(
            ago_ms,
            json!({"type":"task_complete","last_agent_message":"done","error":null}),
        )
    };
    let rows = [
        // Outside the window: not counted.
        started(WINDOW_MS + 60_000),
        failed(WINDOW_MS + 30_000, overloaded.clone()),
        started(5 * 3_600_000),
        failed(5 * 3_600_000 - 1_000, overloaded.clone()),
        started(3_600_000),
        replied(3_500_000),
        started(600_000),
        // A usage limit within the window is not one of these failures.
        failed(590_000, json!("usage_limit_exceeded")),
        started(120_000),
        failed(
            110_000,
            json!({"response_stream_disconnected":{"http_status_code":null}}),
        ),
        started(60_000),
        failed(5_000, overloaded.clone()),
    ];
    assert_eq!(codex_recent(&rows), Some(3));
    // The first record of a tail can be cut short. The count stops there.
    let tail = format!("0000\"}}}}\n{}", lines(&rows[8..]));
    assert_eq!(transient(codex_turn_failure(&tail)), Some(2));
}

// ---------------------------------------------------------------------------------------
// Claude
// ---------------------------------------------------------------------------------------

const SESSION: &str = "0b8bb2ac-7d63-4a8c-9a59-26c8b2f4f0a1";

fn claude(ago_ms: u64, row: Value) -> Value {
    let mut row = row;
    row["sessionId"] = json!(SESSION);
    row["timestamp"] = json!(stamp(NOW_MS - ago_ms));
    row
}

fn api_error(ago_ms: u64, error: &str, api_error: Value, status: Value) -> Value {
    claude(
        ago_ms,
        json!({"type":"assistant","isApiErrorMessage":true,"error":error,
               "apiError":api_error,"apiErrorStatus":status,
               "message":{"role":"assistant","content":[{"type":"text","text":"API Error"}]}}),
    )
}

fn prompt(ago_ms: u64) -> Value {
    claude(
        ago_ms,
        json!({"type":"user","message":{"role":"user","content":"go on"}}),
    )
}

fn turn_note(ago_ms: u64, subtype: &str) -> Value {
    claude(ago_ms, json!({"type":"system","subtype":subtype}))
}

fn worded(mut row: Value, words: &str) -> Value {
    row["message"]["content"][0]["text"] = json!(words);
    row
}

fn with(mut row: Value, field: &str, value: Value) -> Value {
    row[field] = value;
    row
}

/// A 429 that the client marks as a moment's hold.
fn hold() -> Value {
    let row = api_error(5_000, "rate_limit", Value::Null, json!(429));
    with(row, "apiErrorIsTransient", json!(true))
}

fn high_load(words: &str) -> Value {
    worded(
        api_error(5_000, "rate_limit", Value::Null, json!(529)),
        words,
    )
}

fn quota() -> Value {
    json!({"status": "rejected", "resetsAt": 1_764_633_600, "rateLimitType": "five_hour"})
}

/// The account's usage limit, as the client records it.
fn usage_limit() -> Value {
    let row = api_error(
        5_000,
        "rate_limit",
        json!("usage_limit_reached"),
        json!(429),
    );
    worded(
        with(row, "quotaLimits", quota()),
        "You've hit your limit \u{b7} resets 6pm",
    )
}

fn claude_recent(rows: &[Value]) -> Option<u32> {
    transient(claude_turn_failure(&lines(rows)))
}

#[test]
fn claude_failures_that_asking_again_can_get_past() {
    for (error, kind, status) in [
        ("server_error", Value::Null, Value::Null),
        ("server_error", json!("connection_failed"), Value::Null),
        ("server_error", json!("no_response"), Value::Null),
        ("server_error", json!("stream_idle_timeout"), Value::Null),
        ("server_error", json!("computer_slept"), Value::Null),
        ("server_error", json!("empty_completion"), Value::Null),
        ("server_error", json!("request_timeout"), Value::Null),
        ("server_error", json!("unexpected_response"), Value::Null),
        ("server_error", Value::Null, json!(500)),
        ("server_error", Value::Null, json!(503)),
        ("overloaded", Value::Null, json!(529)),
        // A stream that went quiet or a response the client couldn't read can end without a
        // server's answer to classify it.
        ("unknown", json!("stream_idle_timeout"), Value::Null),
        ("unknown", json!("unexpected_response"), Value::Null),
        ("unknown", json!("unexpected_response"), json!(502)),
    ] {
        let rows = [
            prompt(20_000),
            api_error(5_000, error, kind.clone(), status.clone()),
        ];
        let failure =
            claude_turn_failure(&lines(&rows)).unwrap_or_else(|| panic!("{error} {kind} {status}"));
        assert_eq!(
            (failure.kind, failure.recent, failure.at_ms),
            (FailureKind::Transient, 1, NOW_MS - 5_000),
            "{error} {kind} {status}"
        );
        well_formed(&failure);
    }
    for (error, kind, status) in [
        ("rate_limit", Value::Null, json!(429)),
        (
            "rate_limit",
            json!("model_requires_usage_credits"),
            json!(429),
        ),
        ("authentication_failed", Value::Null, json!(401)),
        ("authentication_failed", Value::Null, Value::Null),
        ("invalid_request", Value::Null, json!(400)),
        ("invalid_request", Value::Null, json!(413)),
        ("invalid_request", json!("network_edge_blocked"), json!(403)),
        ("server_error", json!("network_edge_blocked"), Value::Null),
        ("server_error", Value::Null, json!(404)),
        ("unknown", Value::Null, Value::Null),
        ("unknown", json!("network_edge_blocked"), Value::Null),
        ("unknown", json!("unexpected_response"), json!(403)),
        ("unknown", json!("max_output_tokens"), Value::Null),
        ("max_output_tokens", Value::Null, Value::Null),
    ] {
        let rows = [
            prompt(20_000),
            api_error(5_000, error, kind.clone(), status.clone()),
        ];
        assert_eq!(
            claude_turn_failure(&lines(&rows)),
            None,
            "{error} {kind} {status}"
        );
    }
    // The client marks a 429 it calls a moment's hold as transient.
    let limited = |kind: Value, status: Value, transient: Value| {
        let mut row = api_error(5_000, "rate_limit", kind, status);
        row["apiErrorIsTransient"] = transient;
        claude_recent(&[prompt(20_000), row])
    };
    assert_eq!(limited(Value::Null, json!(429), json!(true)), Some(1));
    assert_eq!(limited(Value::Null, Value::Null, json!(true)), Some(1));
    for (kind, status, transient) in [
        (Value::Null, json!(429), json!(false)),
        (Value::Null, json!(429), Value::Null),
        (json!("usage_limit_reached"), json!(429), json!(true)),
        (Value::Null, json!(400), json!(true)),
    ] {
        assert_eq!(
            limited(kind.clone(), status.clone(), transient.clone()),
            None,
            "{kind} {status} {transient}"
        );
    }
    for (what, row) in [
        (
            "a moment's hold in the client's words",
            worded(
                hold(),
                "API Error: Server is temporarily limiting requests (not your usage limit) \u{b7} \
                 this may be a temporary capacity issue.",
            ),
        ),
        // The server sheds a model's load. The client's words are all that tell it apart.
        (
            "high load",
            high_load("Opus is experiencing high load, please use /model to switch to Sonnet"),
        ),
        (
            "high load, short",
            high_load("Fable is experiencing high load. Switch to Sonnet."),
        ),
    ] {
        assert_eq!(claude_recent(&[prompt(20_000), row]), Some(1), "{what}");
    }
}

#[test]
fn a_claude_limit_or_a_coded_failure_is_never_transient() {
    // The client can mark a 429 it can't place as transient, a spend limit among them, and
    // a usage limit can come without its kind. An error code, quota figures or a reset time
    // rule a record out, and an error code rules out any failure.
    let limit = Some(FailureKind::UsageLimit);
    for (what, row, expected) in [
        (
            "spend limit code",
            with(
                hold(),
                "apiErrorCode",
                json!("enforced_spend_limit_reached"),
            ),
            None,
        ),
        ("quota figures", with(hold(), "quotaLimits", quota()), limit),
        (
            "spend limit words",
            worded(
                hold(),
                "API Error: Server is temporarily limiting requests (not your usage limit) \u{b7} \
                 spend limit reached \u{b7} resets Dec 3",
            ),
            limit,
        ),
        (
            "usage limit words",
            worded(hold(), "You've hit your limit \u{b7} resets 6pm"),
            limit,
        ),
        ("the usage limit as recorded", usage_limit(), limit),
        (
            "the usage limit's kind alone",
            api_error(
                5_000,
                "rate_limit",
                json!("usage_limit_reached"),
                json!(429),
            ),
            limit,
        ),
        (
            "high load with quota figures",
            with(
                high_load("Opus is experiencing high load. Switch to Sonnet."),
                "quotaLimits",
                quota(),
            ),
            limit,
        ),
        (
            "server error with a code",
            with(
                api_error(5_000, "server_error", Value::Null, json!(500)),
                "apiErrorCode",
                json!("ccs_no_request_token"),
            ),
            None,
        ),
        (
            "lost connection with a code",
            with(
                api_error(
                    5_000,
                    "server_error",
                    json!("connection_failed"),
                    Value::Null,
                ),
                "apiErrorCode",
                json!("internal_policy_refused"),
            ),
            None,
        ),
        // Limit words on a failure of another kind do not make it a usage limit.
        (
            "limit words on a sign-in failure",
            worded(
                api_error(5_000, "authentication_failed", Value::Null, json!(401)),
                "limit reached \u{b7} resets 6pm",
            ),
            None,
        ),
    ] {
        let failure = claude_turn_failure(&lines(&[prompt(20_000), row]));
        if let Some(failure) = &failure {
            well_formed(failure);
            assert_eq!(failure.summary, "Claude usage limit reached", "{what}");
            assert_eq!(failure.recent, 1, "{what}");
        }
        assert_eq!(kind(failure), expected, "{what}");
    }
    // The policy never continues a usage limit, however old or untouched.
    let failure = claude_turn_failure(&lines(&[prompt(20_000), usage_limit()])).unwrap();
    assert_eq!(
        ContinuationPolicy::default().decide(&failure, 0, &[], None, NOW_MS),
        ContinuationDecision::LeaveToPerson(USAGE_LIMIT)
    );
}

#[test]
fn claude_summaries_name_the_cause_and_never_quote_the_record() {
    let summary = |row: Value| claude_turn_failure(&lines(&[row])).unwrap().summary;
    assert_eq!(
        summary(api_error(5_000, "overloaded", Value::Null, json!(529))),
        "API overloaded (529)"
    );
    assert_eq!(
        summary(api_error(5_000, "server_error", Value::Null, json!(503))),
        "API server error (503)"
    );
    assert_eq!(
        summary(api_error(
            5_000,
            "server_error",
            json!("connection_failed"),
            Value::Null
        )),
        "Connection to the API failed"
    );
    assert_eq!(
        summary(api_error(
            5_000,
            "unknown",
            json!("stream_idle_timeout"),
            Value::Null
        )),
        "API stream went idle"
    );
    assert_eq!(summary(hold()), "API temporarily limiting requests (429)");
    assert_eq!(
        summary(high_load("Opus is experiencing high load.")),
        "Model under high load (529)"
    );
    // Whatever the record's words hold, none of them reach the summary.
    let private = "PRIVATE-WORDS ".repeat(400);
    let row = worded(
        api_error(5_000, "server_error", Value::Null, json!(500)),
        &private,
    );
    let failure = claude_turn_failure(&lines(&[row])).unwrap();
    well_formed(&failure);
    assert!(!failure.summary.contains("PRIVATE"));
    let row = failed(5_000, json!("other"));
    let row = with(row, "note", json!(private));
    let failure = codex_turn_failure(&lines(&[row])).unwrap();
    assert!(!failure.summary.contains("PRIVATE"));
    let row = agy_failed(4, T + 5, &format!("{private} deadline exceeded"));
    let failure = antigravity_turn_failure(&lines(&[row])).unwrap();
    assert_eq!(failure.summary, "Antigravity deadline exceeded");
    // A status too large to be one still fits.
    let row = api_error(5_000, "server_error", Value::Null, json!(u64::MAX));
    well_formed(&claude_turn_failure(&lines(&[row])).unwrap());
}

#[test]
fn a_claude_failure_is_reported_only_while_nothing_has_followed_it() {
    let failure = api_error(
        5_000,
        "server_error",
        json!("connection_failed"),
        Value::Null,
    );
    // The client's own notes on the ended turn, its bookkeeping, and helpers' records do
    // not answer it.
    let quiet = [
        prompt(20_000),
        failure.clone(),
        turn_note(4_000, "turn_duration"),
        turn_note(4_000, "stop_hook_summary"),
        turn_note(3_000, "away_summary"),
        claude(3_000, json!({"type":"last-prompt"})),
        claude(3_000, json!({"type":"ai-title","title":"x"})),
        claude(3_000, json!({"type":"api-request"})),
        json!({"type":"api-request-blob"}),
        json!({"type":"session-owner"}),
        claude(3_000, json!({"type":"pr-link"})),
        json!({"type":"data-flow-records"}),
        json!({"type":"mode"}),
        json!({"type":"permission-mode"}),
        claude(2_000, json!({"type":"assistant","isSidechain":true})),
        claude(2_000, json!({"type":"assistant","agentId":"a1"})),
        claude(2_000, json!({"type":"user","isSidechain":true})),
        json!({"type":"file-history-snapshot","messageId":"m"}),
        json!(7),
        json!([]),
    ];
    let reported = claude_turn_failure(&lines(&quiet)).unwrap();
    assert_eq!(
        (reported.kind, reported.recent, reported.at_ms),
        (FailureKind::Transient, 1, NOW_MS - 5_000)
    );
    // It is the same failure however much follows it.
    assert_eq!(
        claude_turn_failure(&lines(&quiet[..2])).unwrap().id,
        reported.id
    );
    assert_eq!(
        reported.id,
        failure_id("claude", &failure["timestamp"], &[], "")
    );
    for next in [
        prompt(1_000),
        // The person stopped the turn.
        claude(
            1_000,
            json!({"type":"user","message":{"role":"user",
                   "content":[{"type":"text","text":"[Request interrupted by user]"}]}}),
        ),
        claude(
            1_000,
            json!({"type":"assistant","message":{"role":"assistant"}}),
        ),
        claude(1_000, json!({"type":"attachment"})),
        turn_note(1_000, "compact_boundary"),
        claude(1_000, json!({"type":"system"})),
        claude(
            1_000,
            json!({"type":"queue-operation","operation":"enqueue"}),
        ),
        // Rows are not matched against a session id: another conversation's row counts too.
        json!({"type":"user","sessionId":"6e2f3f43-1f8e-4e47-8f3c-4b6f9df29b11",
               "timestamp":stamp(NOW_MS - 2_000)}),
        // A later failure that asking again can't get past.
        api_error(1_000, "authentication_failed", Value::Null, json!(401)),
    ] {
        let rows = [prompt(20_000), failure.clone(), next.clone()];
        assert_eq!(claude_turn_failure(&lines(&rows)), None, "{next}");
    }
    // A later usage limit is the latest failure, and is not transient.
    let rows = [prompt(20_000), failure.clone(), usage_limit()];
    assert_eq!(
        kind(claude_turn_failure(&lines(&rows))),
        Some(FailureKind::UsageLimit)
    );
    // A helper agent's failure is not the conversation's.
    let helper = with(failure.clone(), "isSidechain", json!(true));
    assert_eq!(
        claude_turn_failure(&lines(&[prompt(20_000), helper.clone()])),
        None
    );
    let agent = with(failure.clone(), "agentId", json!("a1"));
    assert_eq!(claude_turn_failure(&lines(&[prompt(20_000), agent])), None);
    let rows = [
        prompt(20_000),
        failure.clone(),
        with(helper, "timestamp", json!(stamp(NOW_MS))),
    ];
    assert_eq!(claude_turn_failure(&lines(&rows)).unwrap().id, reported.id);
    // A record still being written is read once it is complete.
    let unfinished = format!("{}{{\"type\":\"user\"", lines(&quiet));
    assert_eq!(claude_turn_failure(&unfinished), None);
    let whole = lines(&quiet);
    assert_eq!(claude_turn_failure(whole.trim_end()), None);
    // A blank or unreadable line ends the reading.
    assert_eq!(claude_turn_failure(&format!("{whole}\n")), None);
    assert_eq!(claude_turn_failure(&format!("{whole}not json\n")), None);
    assert_eq!(claude_turn_failure(""), None);
    assert_eq!(claude_turn_failure("\n"), None);
    // A tail that begins after the turn's first message still holds the failure.
    let cut = format!("d\":true}}\n{}", lines(&quiet[1..]));
    assert_eq!(claude_turn_failure(&cut).unwrap().id, reported.id);
}

#[test]
fn claude_failures_within_the_window_are_counted() {
    let failure = |ago_ms| api_error(ago_ms, "overloaded", Value::Null, json!(529));
    let rows = [
        prompt(WINDOW_MS + 60_000),
        failure(WINDOW_MS + 30_000),
        prompt(3_600_000),
        failure(3_590_000),
        prompt(120_000),
        api_error(110_000, "rate_limit", Value::Null, json!(429)),
        prompt(50_000),
        failure(45_000),
        prompt(30_000),
        failure(5_000),
    ];
    assert_eq!(claude_recent(&rows), Some(3));
    // A helper agent's failures are not the conversation's.
    let mut rows = rows.to_vec();
    rows.insert(8, with(failure(40_000), "isSidechain", json!(true)));
    assert_eq!(claude_recent(&rows), Some(3));
}

// ---------------------------------------------------------------------------------------
// Antigravity
// ---------------------------------------------------------------------------------------

/// 2027-01-15T08:00:00Z, in seconds.
const T: u64 = 1_800_000_000;

fn agy_stamp(at_secs: u64) -> String {
    let of_day = at_secs - DAY_MS / 1000;
    assert!(of_day < 86_400);
    format!(
        "2027-01-15T{:02}:{:02}:{:02}+00:00",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

fn step(index: u32, at_secs: u64, kind: &str, source: &str) -> Value {
    json!({"step_index":index, "created_at":agy_stamp(at_secs),
           "type":kind, "source":source, "status":"DONE"})
}

fn agy_failed(index: u32, at_secs: u64, error: &str) -> Value {
    let mut row = step(index, at_secs, "ERROR_MESSAGE", "SYSTEM");
    row["error"] = json!(error);
    row
}

fn reported(rows: &[Value]) -> Option<TurnFailure> {
    antigravity_turn_failure(&lines(rows))
}

#[test]
fn antigravity_quota_failures_are_usage_limits_with_a_stable_identity() {
    let exhausted = "Model error: RESOURCE_EXHAUSTED (code 429): quota exceeded";
    let a = agy_failed(4, T + 100, exhausted);
    let b = agy_failed(8, T + 110, exhausted);
    let checkpoint = step(9, T + 111, "CHECKPOINT", "SYSTEM");
    let first = reported(std::slice::from_ref(&a)).unwrap();
    let repeat = reported(&[a, b.clone(), checkpoint]).unwrap();
    assert_eq!(first.kind, FailureKind::UsageLimit);
    assert_eq!(first.at_ms, (T + 100) * 1000);
    assert_eq!((repeat.kind, repeat.recent), (FailureKind::UsageLimit, 2));
    assert_ne!(repeat.id, first.id);
    well_formed(&repeat);
    assert_eq!(repeat.summary, "Antigravity usage limit reached");
    // The same step reads as the same failure whatever surrounds it.
    assert_eq!(reported(std::slice::from_ref(&b)).unwrap().id, repeat.id);
    // Timestamps can have only second resolution. The step tells two failures apart.
    let same_second = agy_failed(12, T + 110, exhausted);
    assert_ne!(reported(&[same_second]).unwrap().id, repeat.id);
    for words in [
        "Quota exceeded",
        "You have reached the quota for this model",
        "You have exhausted your quota",
        "Antigravity usage limit",
        "Your quota has been exhausted",
        "Your quota will reset in 2 hours",
    ] {
        assert_eq!(
            kind(reported(&[agy_failed(1, T + 50, words)])),
            Some(FailureKind::UsageLimit),
            "{words}"
        );
    }
    assert_eq!(
        ContinuationPolicy::default().decide(&repeat, 0, &[], None, (T + 600) * 1000),
        ContinuationDecision::LeaveToPerson(USAGE_LIMIT)
    );
}

#[test]
fn antigravity_transient_failures_are_counted_and_ordinary_failures_wait() {
    let dropped = "Service error: UNAVAILABLE (code 503): service temporarily unavailable";
    let interrupted = "The stream was interrupted. Please continue the conversation.";
    let a = agy_failed(1, T + 2, dropped);
    let b = agy_failed(5, T + 60, interrupted);
    let failure = reported(&[a.clone(), b.clone()]).unwrap();
    assert_eq!(
        (failure.kind, failure.recent, failure.at_ms),
        (FailureKind::Transient, 2, (T + 60) * 1000)
    );
    assert_eq!(failure.summary, "Antigravity stream interrupted");
    well_formed(&failure);
    for (words, summary) in [
        (dropped, "Antigravity service unavailable (503)"),
        (
            "Service error: INTERNAL (code 500): try again",
            "Antigravity internal error (500)",
        ),
        ("Deadline exceeded", "Antigravity deadline exceeded"),
        (
            "read tcp: connection reset by peer",
            "Antigravity connection reset",
        ),
        ("stream idle timeout", "Antigravity stream went idle"),
    ] {
        let failure = reported(&[agy_failed(1, T + 50, words)]).unwrap();
        assert_eq!(failure.kind, FailureKind::Transient, "{words}");
        assert_eq!(failure.summary, summary);
    }
    for words in [
        "Access denied",
        "Permission denied (code 403)",
        "authentication failed",
        "Canceled by user",
        // A dropped stream is only the service's own word when its error starts with it.
        "The tool reported: the stream was interrupted.",
        "",
    ] {
        assert_eq!(reported(&[agy_failed(1, T + 50, words)]), None, "{words}");
    }
    // A quota failure is not counted with the transient ones, nor one out of the window.
    let old = agy_failed(0, T - WINDOW_MS / 1000 + 59, dropped);
    let quota = agy_failed(2, T + 30, "Quota exceeded");
    let failure = reported(&[old, a, quota, b.clone()]).unwrap();
    assert_eq!(failure.recent, 2);
    // Only the provider's error field is read, and only on its own finished error.
    let mut quoted = step(6, T + 61, "ERROR_MESSAGE", "SYSTEM");
    quoted["content"] = json!(dropped);
    assert_eq!(reported(&[quoted.clone()]), None);
    quoted["error"] = json!({"message": dropped});
    assert_eq!(reported(&[quoted]), None);
    for (field, value) in [
        ("status", "RUNNING"),
        ("source", "MODEL"),
        ("type", "GENERIC"),
    ] {
        assert_eq!(
            reported(&[with(b.clone(), field, json!(value))]),
            None,
            "{field}"
        );
    }
    // A checkpoint may follow the failure. A step still being written, or an unreadable
    // one, means nothing is reported.
    let checkpoint = step(9, T + 61, "CHECKPOINT", "SYSTEM");
    let text = lines(&[b.clone(), checkpoint]);
    assert_eq!(
        kind(antigravity_turn_failure(&text)),
        Some(FailureKind::Transient)
    );
    assert_eq!(
        kind(antigravity_turn_failure(&format!("{text}\n\n"))),
        Some(FailureKind::Transient)
    );
    assert_eq!(
        antigravity_turn_failure(&format!("{text}{{\"type\":\"CHECK")),
        None
    );
    assert_eq!(antigravity_turn_failure(&format!("{text}7\n")), None);
    assert_eq!(antigravity_turn_failure(""), None);
    // A failure without a time is reported, and the policy leaves it alone.
    let mut untimed = b;
    untimed.as_object_mut().unwrap().remove("created_at");
    let failure = reported(&[untimed]).unwrap();
    assert_eq!(failure.at_ms, 0);
    well_formed(&failure);
}

#[test]
fn antigravity_causes_match_the_adapters_patterns() {
    let mut here: Vec<&str> = AGY_TRANSIENT_CAUSES
        .iter()
        .map(|(words, _)| *words)
        .collect();
    here.push(AGY_STREAM_INTERRUPTED);
    here.sort_unstable();
    let mut there = crate::antigravity::TRANSIENT_ERROR_PATTERNS.to_vec();
    there.sort_unstable();
    assert_eq!(here, there);
}

// ---------------------------------------------------------------------------------------
// Reading the end of a file
// ---------------------------------------------------------------------------------------

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "vapor-interrupted-test-{label}-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn read_tail_returns_whole_lines_from_the_end_of_a_file() {
    let dir = temp_dir("tail");
    let path = dir.join("transcript.jsonl");
    fs::write(&path, "first\nsecond\nthird\n").unwrap();
    // Shorter than the most to read: all of it.
    assert_eq!(read_tail(&path, 1024).unwrap(), "first\nsecond\nthird\n");
    assert_eq!(read_tail(&path, 19).unwrap(), "first\nsecond\nthird\n");
    assert_eq!(
        read_tail(&path, usize::MAX).unwrap(),
        "first\nsecond\nthird\n"
    );
    // Longer: the line the tail begins inside is dropped.
    assert_eq!(read_tail(&path, 10).unwrap(), "third\n");
    assert_eq!(read_tail(&path, 18).unwrap(), "second\nthird\n");
    // A tail that begins exactly at a line's start keeps that line.
    assert_eq!(read_tail(&path, 13).unwrap(), "second\nthird\n");
    assert_eq!(read_tail(&path, 6).unwrap(), "third\n");
    // A tail inside the last line holds no whole line.
    assert_eq!(read_tail(&path, 5).unwrap(), "");
    assert_eq!(read_tail(&path, 1).unwrap(), "");
    assert_eq!(read_tail(&path, 0).unwrap(), "");
    // A last line still being written is returned as it is.
    fs::write(&path, "first\nsecond\nthi").unwrap();
    assert_eq!(read_tail(&path, 12).unwrap(), "second\nthi");
    assert_eq!(read_tail(&path, 3).unwrap(), "thi");
    assert_eq!(read_tail(&path, 2).unwrap(), "");
    // Bytes that are not UTF-8 are replaced, and a cut character is dropped with its line.
    fs::write(&path, b"caf\xc3\xa9\n\xff\xfe\nlast\n").unwrap();
    assert_eq!(read_tail(&path, 9).unwrap(), "\u{fffd}\u{fffd}\nlast\n");
    assert_eq!(
        read_tail(&path, 64).unwrap(),
        "caf\u{e9}\n\u{fffd}\u{fffd}\nlast\n"
    );
    fs::write(&path, "").unwrap();
    assert_eq!(read_tail(&path, 64).unwrap(), "");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_tail_reads_only_a_regular_file() {
    let dir = temp_dir("refused");
    let missing = read_tail(&dir.join("missing.jsonl"), 64).unwrap_err();
    assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    let directory = read_tail(&dir, 64).unwrap_err();
    assert_eq!(directory.kind(), io::ErrorKind::InvalidInput);
    #[cfg(unix)]
    {
        let real = dir.join("real.jsonl");
        fs::write(&real, "line\n").unwrap();
        let link = dir.join("link.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(read_tail(&real, 64).unwrap(), "line\n");
        let linked = read_tail(&link, 64).unwrap_err();
        assert_eq!(linked.kind(), io::ErrorKind::InvalidInput);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_failure_is_found_in_the_tail_of_a_long_transcript() {
    let dir = temp_dir("long");
    let path = dir.join("transcript.jsonl");
    let mut rows: Vec<Value> = (0..400).map(|i| prompt(3_600_000 - i)).collect();
    rows.push(api_error(5_000, "overloaded", Value::Null, json!(529)));
    rows.push(turn_note(4_000, "turn_duration"));
    fs::write(&path, lines(&rows)).unwrap();
    assert!(fs::metadata(&path).unwrap().len() > 8 * 1024);
    let tail = read_tail(&path, 2 * 1024).unwrap();
    assert!(tail.len() <= 2 * 1024);
    let failure = claude_turn_failure(&tail).unwrap();
    assert_eq!(failure, claude_turn_failure(&lines(&rows)).unwrap());
    assert_eq!(failure.summary, "API overloaded (529)");
    let _ = fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------------------

use ContinuationDecision::{Continue, LeaveToPerson, WaitUntil};

/// When this terminal's client started: an hour before the fixtures' failures.
const STARTED_MS: u64 = NOW_MS - 3_600_000;

fn transient_failure(at_ms: u64, recent: u32) -> TurnFailure {
    TurnFailure {
        id: "f".into(),
        kind: FailureKind::Transient,
        at_ms,
        summary: "API overloaded (529)".into(),
        recent,
    }
}

fn decide(
    failure: &TurnFailure,
    attempted_at_ms: &[u64],
    last_typed_at_ms: Option<u64>,
    now_ms: u64,
) -> ContinuationDecision {
    ContinuationPolicy::default().decide(
        failure,
        STARTED_MS,
        attempted_at_ms,
        last_typed_at_ms,
        now_ms,
    )
}

#[test]
fn the_default_policy_is_fifteen_seconds_to_half_an_hour_over_six_hours() {
    assert_eq!(
        ContinuationPolicy::default(),
        ContinuationPolicy {
            first_wait_ms: 15_000,
            longest_wait_ms: 1_800_000,
            window_ms: 21_600_000,
            most_failures: 12,
        }
    );
    assert_eq!(
        CONTINUE_PROMPT,
        "Continue the interrupted turn from the last confirmed result. Check completed work before repeating any action."
    );
}

#[test]
fn each_failure_doubles_the_wait_up_to_half_an_hour() {
    let waits = [
        15_000, 30_000, 60_000, 120_000, 240_000, 480_000, 960_000, 1_800_000, 1_800_000,
        1_800_000, 1_800_000, 1_800_000,
    ];
    for (recent, wait) in (1u32..).zip(waits) {
        // Counted from the transcript.
        let failure = transient_failure(NOW_MS, recent);
        assert_eq!(
            decide(&failure, &[], None, NOW_MS),
            WaitUntil(NOW_MS + wait)
        );
        assert_eq!(
            decide(&failure, &[], None, NOW_MS + wait - 1),
            WaitUntil(NOW_MS + wait),
            "{recent}"
        );
        assert_eq!(
            decide(&failure, &[], None, NOW_MS + wait),
            Continue,
            "{recent}"
        );
        // Counted from this session's own continuations, a minute apart before the failure.
        let attempts: Vec<u64> = (1..u64::from(recent))
            .map(|n| NOW_MS - n * 60_000)
            .collect();
        let failure = transient_failure(NOW_MS, 1);
        assert_eq!(
            decide(&failure, &attempts, None, NOW_MS + wait - 1),
            WaitUntil(NOW_MS + wait),
            "{recent}"
        );
        assert_eq!(
            decide(&failure, &attempts, None, NOW_MS + wait),
            Continue,
            "{recent}"
        );
    }
    // A count of none is treated as the first failure.
    assert_eq!(
        decide(&transient_failure(NOW_MS, 0), &[], None, NOW_MS),
        WaitUntil(NOW_MS + 15_000)
    );
    // The larger of the two counts decides.
    let attempts = [NOW_MS - 120_000, NOW_MS - 60_000];
    assert_eq!(
        decide(&transient_failure(NOW_MS, 2), &attempts, None, NOW_MS),
        WaitUntil(NOW_MS + 60_000)
    );
    assert_eq!(
        decide(&transient_failure(NOW_MS, 5), &attempts, None, NOW_MS),
        WaitUntil(NOW_MS + 240_000)
    );
}

#[test]
fn a_thirteenth_failure_within_six_hours_is_left_to_the_person() {
    let later = NOW_MS + LONGEST_WAIT_MS;
    assert_eq!(
        decide(&transient_failure(NOW_MS, 12), &[], None, later),
        Continue
    );
    assert_eq!(
        decide(&transient_failure(NOW_MS, 13), &[], None, later),
        LeaveToPerson(TOO_MANY)
    );
    assert_eq!(
        decide(&transient_failure(NOW_MS, u32::MAX), &[], None, later),
        LeaveToPerson(TOO_MANY)
    );
    // Twelve continuations typed in the window make the next failure the thirteenth, even
    // when the transcript text holds only the latest.
    let attempts: Vec<u64> = (1..=12).map(|n| NOW_MS - n * 60_000).collect();
    let failure = transient_failure(NOW_MS, 1);
    assert_eq!(
        decide(&failure, &attempts, None, later),
        LeaveToPerson(TOO_MANY)
    );
    assert_eq!(decide(&failure, &attempts[1..], None, later), Continue);
    // Continuations that have left the window no longer count.
    let mut aged = attempts.clone();
    aged[11] = later - WINDOW_MS;
    assert_eq!(decide(&failure, &aged, None, later), Continue);
    aged[11] = later - WINDOW_MS + 1;
    assert_eq!(
        decide(&failure, &aged, None, later),
        LeaveToPerson(TOO_MANY)
    );
}

#[test]
fn a_failure_older_than_six_hours_is_left_to_the_person() {
    let failure = transient_failure(NOW_MS, 1);
    assert_eq!(
        decide(&failure, &[], None, NOW_MS + WINDOW_MS - 1),
        Continue
    );
    assert_eq!(
        decide(&failure, &[], None, NOW_MS + WINDOW_MS),
        LeaveToPerson(TOO_OLD)
    );
    assert_eq!(
        decide(&failure, &[], None, NOW_MS + 10 * WINDOW_MS),
        LeaveToPerson(TOO_OLD)
    );
}

#[test]
fn typing_after_the_failure_leaves_it_to_the_person_for_good() {
    let failure = transient_failure(NOW_MS, 1);
    let due = NOW_MS + 15_000;
    assert_eq!(decide(&failure, &[], Some(NOW_MS - 1), due), Continue);
    assert_eq!(decide(&failure, &[], Some(0), due), Continue);
    for typed in [NOW_MS, NOW_MS + 1, NOW_MS + 5_000] {
        // Before the wait is over, when it is over, and long after.
        for now_ms in [typed.max(NOW_MS + 1), due, due + 3_600_000] {
            assert_eq!(
                decide(&failure, &[], Some(typed), now_ms),
                LeaveToPerson(TYPED_SINCE),
                "{typed} {now_ms}"
            );
        }
    }
}

#[test]
fn each_failure_is_continued_at_most_once() {
    let failure = transient_failure(NOW_MS, 1);
    let due = NOW_MS + 15_000;
    assert_eq!(decide(&failure, &[], None, due), Continue);
    // The caller typed the continuation and recorded when.
    let mut attempts = vec![due];
    for now_ms in [due, due + 1, due + 60_000, due + WINDOW_MS] {
        assert_eq!(
            decide(&failure, &attempts, None, now_ms),
            LeaveToPerson(ALREADY_CONTINUED),
            "{now_ms}"
        );
    }
    // The continued turn failed again: a new failure, waiting twice as long.
    let again = transient_failure(due + 40_000, 1);
    assert_eq!(
        decide(&again, &attempts, None, again.at_ms + 29_999),
        WaitUntil(again.at_ms + 30_000)
    );
    assert_eq!(
        decide(&again, &attempts, None, again.at_ms + 30_000),
        Continue
    );
    attempts.push(again.at_ms + 30_000);
    assert_eq!(
        decide(&again, &attempts, None, again.at_ms + 30_001),
        LeaveToPerson(ALREADY_CONTINUED)
    );
    // The order the continuations are listed in does not matter.
    attempts.reverse();
    assert_eq!(
        decide(&again, &attempts, None, again.at_ms + 30_001),
        LeaveToPerson(ALREADY_CONTINUED)
    );
}

#[test]
fn only_this_sessions_own_timed_transient_failures_are_continued() {
    let due = NOW_MS + 15_000;
    let limit = TurnFailure {
        kind: FailureKind::UsageLimit,
        ..transient_failure(NOW_MS, 1)
    };
    assert_eq!(decide(&limit, &[], None, due), LeaveToPerson(USAGE_LIMIT));
    assert_eq!(
        decide(&transient_failure(0, 1), &[], None, due),
        LeaveToPerson(NO_TIMESTAMP)
    );
    // A failure from before this terminal's client started came with the conversation it
    // resumed, and one from the instant it started cannot be told apart.
    let policy = ContinuationPolicy::default();
    let failure = transient_failure(NOW_MS, 1);
    assert_eq!(
        policy.decide(&failure, NOW_MS + 1, &[], None, due),
        LeaveToPerson(NOT_THIS_SESSION)
    );
    assert_eq!(
        policy.decide(&failure, NOW_MS, &[], None, due),
        LeaveToPerson(NOT_THIS_SESSION)
    );
    assert_eq!(
        policy.decide(&failure, NOW_MS - 1, &[], None, due),
        Continue
    );
    assert_eq!(policy.decide(&failure, 0, &[], None, due), Continue);
    // A failure stamped in the future is not this terminal's to answer.
    assert_eq!(
        decide(&failure, &[], None, NOW_MS - 1),
        LeaveToPerson(AHEAD_OF_CLOCK)
    );
}

#[test]
fn a_custom_policy_cannot_overflow() {
    let policy = ContinuationPolicy {
        first_wait_ms: u64::MAX / 2,
        longest_wait_ms: u64::MAX,
        window_ms: u64::MAX,
        most_failures: u32::MAX,
    };
    let failure = transient_failure(u64::MAX - 5, u32::MAX);
    assert_eq!(
        policy.decide(&failure, 0, &[1, 2, 3], None, u64::MAX - 1),
        WaitUntil(u64::MAX)
    );
    let none = ContinuationPolicy {
        first_wait_ms: 0,
        longest_wait_ms: 0,
        window_ms: 0,
        most_failures: 0,
    };
    let failure = transient_failure(NOW_MS, 1);
    assert_eq!(
        none.decide(&failure, 0, &[], None, NOW_MS),
        LeaveToPerson(TOO_OLD)
    );
}

#[test]
fn a_parsed_failure_is_continued_once_its_wait_is_over() {
    let rows = [
        prompt(60_000),
        api_error(20_000, "overloaded", Value::Null, json!(529)),
        turn_note(19_000, "turn_duration"),
    ];
    let failure = claude_turn_failure(&lines(&rows)).unwrap();
    assert_eq!(
        decide(&failure, &[], None, NOW_MS - 10_000),
        WaitUntil(NOW_MS - 5_000)
    );
    assert_eq!(decide(&failure, &[], None, NOW_MS), Continue);
    assert_eq!(
        decide(&failure, &[], Some(NOW_MS - 10_000), NOW_MS),
        LeaveToPerson(TYPED_SINCE)
    );
    assert_eq!(
        decide(&failure, &[NOW_MS], None, NOW_MS + 1),
        LeaveToPerson(ALREADY_CONTINUED)
    );
}

// ---------------------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------------------

const KEYS: &[&str] = &[
    "type",
    "subtype",
    "isApiErrorMessage",
    "error",
    "apiError",
    "apiErrorStatus",
    "apiErrorCode",
    "apiErrorIsTransient",
    "quotaLimits",
    "message",
    "content",
    "text",
    "timestamp",
    "isSidechain",
    "agentId",
    "payload",
    "codex_error_info",
    "last_agent_message",
    "http_status_code",
    "http_connection_failed",
    "response_stream_disconnected",
    "source",
    "status",
    "created_at",
    "step_index",
];

const WORDS: &[&str] = &[
    "assistant",
    "user",
    "system",
    "attachment",
    "turn_duration",
    "server_error",
    "overloaded",
    "rate_limit",
    "unknown",
    "connection_failed",
    "usage_limit_reached",
    "event_msg",
    "task_complete",
    "task_started",
    "error",
    "server_overloaded",
    "other",
    "usage_limit_exceeded",
    "stream disconnected before completion: reset",
    "ERROR_MESSAGE",
    "CHECKPOINT",
    "SYSTEM",
    "DONE",
    "Quota exceeded",
    "The stream was interrupted.",
    "Opus is experiencing high load",
    "You've hit your limit \u{b7} resets 6pm",
    "2027-01-15T08:00:00.000Z",
    "2027-01-15T09:30:00+00:00",
    "2027-01-15T",
];

/// A JSON value made of the fields and words the parsers look for, nested any which way.
fn field() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        (0u64..700).prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        prop::sample::select(WORDS).prop_map(Value::from),
        ".{0,12}".prop_map(Value::from),
    ];
    leaf.prop_recursive(3, 24, 5, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::from),
            object(inner),
        ]
    })
}

fn object(inner: impl Strategy<Value = Value>) -> impl Strategy<Value = Value> {
    prop::collection::vec((prop::sample::select(KEYS), inner), 0..8).prop_map(|fields| {
        Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    })
}

/// Records one to a line, the last one possibly cut short.
fn records() -> impl Strategy<Value = String> {
    (
        prop::collection::vec(object(field()), 0..8),
        any::<prop::sample::Index>(),
        any::<bool>(),
    )
        .prop_map(|(rows, cut, whole)| {
            let mut text = lines(&rows);
            if !whole && !text.is_empty() {
                let mut end = cut.index(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
            text
        })
}

fn any_text() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<String>(),
        "[ -~\\n\\r\\t{}\\[\\]\":,0-9]{0,200}",
        records()
    ]
}

fn check(failure: Option<TurnFailure>, now_ms: u64) {
    let Some(failure) = failure else {
        return;
    };
    well_formed(&failure);
    let decision = ContinuationPolicy::default().decide(&failure, 0, &[], None, now_ms);
    if failure.kind == FailureKind::UsageLimit {
        assert!(matches!(decision, LeaveToPerson(_)));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn the_parsers_never_panic_and_report_only_well_formed_failures(
        text in any_text(),
        now_ms in any::<u64>(),
    ) {
        check(claude_turn_failure(&text), now_ms);
        check(codex_turn_failure(&text), now_ms);
        check(antigravity_turn_failure(&text), now_ms);
    }

    #[test]
    fn anything_later_in_the_conversation_answers_a_failure(
        text in any_text(),
        failed_first in any::<bool>(),
        typed in "[^\\n\\r]{0,40}",
    ) {
        // A real failure first, so the property is not only about text that holds none.
        let claude_text = if failed_first {
            format!("{text}\n{}", lines(&[api_error(5_000, "overloaded", Value::Null, json!(529))]))
        } else {
            text.clone()
        };
        let user = claude(1_000, json!({"type":"user","message":{"role":"user","content":typed}}));
        prop_assert_eq!(claude_turn_failure(&format!("{claude_text}{user}\n")), None);
        prop_assert_eq!(claude_turn_failure(&format!("{claude_text}\n{user}\n")), None);

        let codex_text = if failed_first {
            format!("{text}\n{}", lines(&[failed(5_000, json!("server_overloaded"))]))
        } else {
            text.clone()
        };
        for next in ["task_started", "turn_started", "turn_aborted", "user_message"] {
            let next = codex(1_000, json!({"type":next,"message":typed}));
            prop_assert_eq!(codex_turn_failure(&format!("{codex_text}\n{next}\n")), None);
        }

        let agy_text = if failed_first {
            format!("{text}\n{}", lines(&[agy_failed(4, T + 5, "Deadline exceeded")]))
        } else {
            text
        };
        let mut next = step(5, T + 10, "USER_INPUT", "USER_EXPLICIT");
        next["content"] = json!(typed);
        prop_assert_eq!(antigravity_turn_failure(&format!("{agy_text}\n{next}\n")), None);
    }

    #[test]
    fn a_real_failure_survives_whatever_precedes_it(text in any_text()) {
        let row = api_error(5_000, "overloaded", Value::Null, json!(529));
        let failure = claude_turn_failure(&format!("{text}\n{row}\n")).unwrap();
        prop_assert_eq!(&failure.id, &claude_turn_failure(&lines(&[row])).unwrap().id);
        prop_assert_eq!(failure.kind, FailureKind::Transient);

        let row = failed(5_000, json!("server_overloaded"));
        let failure = codex_turn_failure(&format!("{text}\n{row}\n")).unwrap();
        prop_assert_eq!(&failure.id, &codex_turn_failure(&lines(&[row])).unwrap().id);

        let row = agy_failed(4, T + 5, "Deadline exceeded");
        let failure = antigravity_turn_failure(&format!("{text}\n{row}\n")).unwrap();
        prop_assert_eq!(&failure.id, &antigravity_turn_failure(&lines(&[row])).unwrap().id);
    }

    #[test]
    fn newer_antigravity_activity_or_quoted_errors_never_report_a_failure(
        index in 1u32..256,
        source in prop_oneof![Just("MODEL"), Just("USER_EXPLICIT")],
        kind in prop_oneof![
            Just("PLANNER_RESPONSE"),
            Just("SYSTEM_MESSAGE"),
            Just("GENERIC"),
            Just("USER_INPUT"),
            Just("UNKNOWN"),
        ],
    ) {
        let mut row = step(index, T + 10, kind, source);
        row["content"] = json!("usage limit");
        row["error"] = json!("quota exceeded");
        let failure = agy_failed(index - 1, T + 5, "quota exceeded");
        prop_assert_eq!(reported(&[failure, row.clone()]), None);
        row["type"] = json!("ERROR_MESSAGE");
        prop_assert_eq!(reported(&[row]), None);
    }

    #[test]
    fn the_policy_only_continues_an_untouched_timed_transient_failure(
        recent in prop_oneof![0u32..16, any::<u32>()],
        limit in prop::bool::weighted(0.1),
        // Everything else is placed around the failure: an hour before it to eight after.
        started in prop_oneof![Just(0u64), around()],
        attempts in prop::collection::vec(prop_oneof![9 => before(), 1 => around()], 0..16),
        typed in prop::option::of(prop_oneof![9 => before(), 1 => around()]),
        now_ms in prop_oneof![1 => around(), 9 => after()],
    ) {
        let mut failure = transient_failure(NOW_MS, recent);
        if limit {
            failure.kind = FailureKind::UsageLimit;
        }
        let at_ms = failure.at_ms;
        let policy = ContinuationPolicy::default();
        match policy.decide(&failure, started, &attempts, typed, now_ms) {
            Continue => {
                prop_assert!(!limit && at_ms > started && at_ms <= now_ms);
                prop_assert!(now_ms - at_ms >= FIRST_WAIT_MS && now_ms - at_ms < WINDOW_MS);
                prop_assert!(recent <= MOST_FAILURES);
                prop_assert!(typed.is_none_or(|typed| typed < at_ms));
                prop_assert!(attempts.iter().all(|attempt| *attempt < at_ms));
                prop_assert!(attempts.iter().filter(|a| now_ms - **a < WINDOW_MS).count() < 12);
            }
            WaitUntil(due) => {
                prop_assert!(!limit && due > now_ms);
                prop_assert!(due - at_ms >= FIRST_WAIT_MS && due - at_ms <= LONGEST_WAIT_MS);
                // Asked again when the wait is over, the answer is to continue.
                prop_assert_eq!(policy.decide(&failure, started, &attempts, typed, due), Continue);
            }
            LeaveToPerson(reason) => prop_assert!(!reason.is_empty()),
        }
    }
}

/// A time within the eight hours before the fixture failure.
fn before() -> impl Strategy<Value = u64> {
    (1u64..8 * 3_600_000).prop_map(|ago_ms| NOW_MS - ago_ms)
}

/// A time within a minute either side of the fixture failure.
fn around() -> impl Strategy<Value = u64> {
    (0u64..120_000).prop_map(|ms| NOW_MS - 60_000 + ms)
}

/// A time within the eight hours after the fixture failure.
fn after() -> impl Strategy<Value = u64> {
    (0u64..8 * 3_600_000).prop_map(|ms| NOW_MS + ms)
}
