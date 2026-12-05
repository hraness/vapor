//! Program Status Protocol (`OSC 7501`): the terminal status channel Rex understands and
//! that Claude Code, Codex, and Antigravity emit natively.
//!
//! Wire format (fields joined by `:`; `title`/`msg` are base64 so they can never contain a
//! separator or terminator):
//!
//! ```text
//! ESC ] 7501 ; state=<idle|working|blocked|done|error> : app=<name>
//!              [: id=<id>] [: kind=<permission|question|auth>] [: progress=<0-100>]
//!              [: title=<base64>] [: msg=<base64>]  (ST | BEL)
//! ESC ] 7501 ; state=clear [: id=<id>]  (ST | BEL)
//! ESC ] 7501 ; ?  (ST | BEL)                         capability query
//! ESC ] 7501 ; ?:states=...:kinds=...  (ST | BEL)    capability reply (terminal -> program)
//! ```
//!
//! Everything here is zero-I/O and bounded: untrusted terminal bytes can never allocate
//! more than the caps below or inject control characters into a decoded message.

use std::fmt;

/// Application name Vapor uses for the status reports it originates itself.
pub const VAPOR_APP_NAME: &str = "vapor";

/// Maximum decoded characters retained for a report's `title`.
pub const MAX_TITLE_CHARS: usize = 192;
/// Maximum decoded characters retained for a report's `msg`.
pub const MAX_MESSAGE_CHARS: usize = 512;
/// Maximum characters retained for `app` and `id` tokens.
pub const MAX_TOKEN_CHARS: usize = 64;

/// Capability reply a terminal sends to a program that asked `OSC 7501 ; ?`.
pub const CAPABILITY_REPLY: &str =
    "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07";

/// Program Status Protocol (`OSC 7501`) status values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgramStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

impl ProgramStatus {
    /// Returns the canonical lowercase wire string for this status.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "blocked" => Some(Self::Blocked),
            "done" => Some(Self::Done),
            "error" => Some(Self::Error),
            _ => None,
        }
    }
}

impl fmt::Display for ProgramStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a program in the `blocked` state is waiting on a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockedKind {
    /// A tool, command, or folder-trust approval.
    Permission,
    /// The agent asked the person something (question, plan approval).
    Question,
    /// Sign-in or re-authentication is required.
    Auth,
}

impl BlockedKind {
    /// Returns the canonical lowercase wire string for this kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "permission" => Some(Self::Permission),
            "question" => Some(Self::Question),
            "auth" => Some(Self::Auth),
            _ => None,
        }
    }
}

/// One decoded status report.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StatusReport {
    pub state: ProgramStatus,
    /// Reporting application (`claude-code`, `codex`, `antigravity`, `vapor`); empty if absent.
    pub app: String,
    /// Present only for `blocked` reports that say what they are waiting for.
    pub kind: Option<BlockedKind>,
    pub id: Option<String>,
    pub progress: Option<u8>,
    pub title: Option<String>,
    pub message: Option<String>,
}

impl StatusReport {
    /// Creates a report for `state` originated by Vapor itself.
    #[must_use]
    pub fn from_vapor(state: ProgramStatus, message: &str) -> Self {
        let message = sanitize_osc_message(message);
        Self {
            state,
            app: VAPOR_APP_NAME.to_string(),
            kind: None,
            id: None,
            progress: None,
            title: None,
            message: (!message.is_empty()).then_some(message),
        }
    }
}

/// A complete `OSC 7501` frame seen in a program's output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StatusFrame {
    /// The program asked whether the terminal understands the protocol.
    Query,
    /// The program withdrew its status (optionally only the entry named `id`).
    Clear {
        id: Option<String>,
    },
    Report(StatusReport),
}

/// Strips all C0/C1/DEL control characters (including BEL `0x07`, ESC `0x1B`, CR, LF, NUL)
/// from a message so it cannot terminate a sequence early or inject one.
#[must_use]
pub fn sanitize_osc_message(message: &str) -> String {
    message.chars().filter(|c| !c.is_control()).collect()
}

/// Parses the payload of an `OSC 7501` sequence: the bytes after `7501;` and before the
/// terminator. Returns `None` for capability replies and anything malformed.
#[must_use]
pub fn parse_osc_7501_payload(payload: &[u8]) -> Option<StatusFrame> {
    let text = std::str::from_utf8(payload).ok()?;
    if text == "?" {
        return Some(StatusFrame::Query);
    }
    if text.starts_with('?') {
        return None;
    }

    let mut state: Option<&str> = None;
    let mut app = String::new();
    let mut kind = None;
    let mut id = None;
    let mut progress = None;
    let mut title = None;
    let mut message = None;

    for field in text.split(':') {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        match key {
            "state" => state = Some(value),
            "app" => app = clean_token(value),
            "kind" => kind = BlockedKind::parse(value),
            "id" => id = Some(clean_token(value)).filter(|v| !v.is_empty()),
            "progress" => {
                progress = value
                    .parse::<u32>()
                    .ok()
                    .and_then(|p| u8::try_from(p.min(100)).ok());
            }
            "title" => title = decode_text(value, MAX_TITLE_CHARS),
            "msg" => message = decode_text(value, MAX_MESSAGE_CHARS),
            _ => {}
        }
    }

    let state = state?;
    if state == "clear" {
        return Some(StatusFrame::Clear { id });
    }
    let state = ProgramStatus::parse(state)?;
    Some(StatusFrame::Report(StatusReport {
        state,
        app,
        kind: if state == ProgramStatus::Blocked {
            kind
        } else {
            None
        },
        id,
        progress,
        title,
        message,
    }))
}

/// Encodes `report` as an `OSC 7501` sequence terminated with ST (`ESC \`).
#[must_use]
pub fn encode_status_report(report: &StatusReport) -> String {
    let mut out = String::with_capacity(64);
    out.push_str("\x1b]7501;state=");
    out.push_str(report.state.as_str());
    let app = clean_token(&report.app);
    if !app.is_empty() {
        out.push_str(":app=");
        out.push_str(&app);
    }
    if let Some(id) = report
        .id
        .as_deref()
        .map(clean_token)
        .filter(|v| !v.is_empty())
    {
        out.push_str(":id=");
        out.push_str(&id);
    }
    if report.state == ProgramStatus::Blocked
        && let Some(kind) = report.kind
    {
        out.push_str(":kind=");
        out.push_str(kind.as_str());
    }
    if matches!(
        report.state,
        ProgramStatus::Working | ProgramStatus::Blocked
    ) && let Some(progress) = report.progress
    {
        out.push_str(":progress=");
        out.push_str(&progress.min(100).to_string());
    }
    if let Some(title) = report.title.as_deref().map(sanitize_osc_message)
        && !title.is_empty()
    {
        out.push_str(":title=");
        out.push_str(&base64_encode(
            truncate_chars(&title, MAX_TITLE_CHARS).as_bytes(),
        ));
    }
    if let Some(message) = report.message.as_deref().map(sanitize_osc_message)
        && !message.is_empty()
    {
        out.push_str(":msg=");
        out.push_str(&base64_encode(
            truncate_chars(&message, MAX_MESSAGE_CHARS).as_bytes(),
        ));
    }
    out.push_str("\x1b\\");
    out
}

/// Encodes a status report originated by Vapor (`app=vapor`) with an optional message.
#[must_use]
pub fn encode_osc_7501(status: ProgramStatus, message: &str) -> String {
    encode_status_report(&StatusReport::from_vapor(status, message))
}

fn clean_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'))
        .take(MAX_TOKEN_CHARS)
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

fn decode_text(encoded: &str, max_chars: usize) -> Option<String> {
    let bytes = base64_decode(encoded.as_bytes())?;
    let text = String::from_utf8_lossy(&bytes);
    let clean: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    let clean = clean.trim().to_string();
    (!clean.is_empty()).then_some(clean)
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(BASE64_ALPHABET[usize::from(b0 >> 2)]));
        out.push(char::from(
            BASE64_ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                BASE64_ALPHABET[usize::from(((b1 & 0x0F) << 2) | (b2 >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(BASE64_ALPHABET[usize::from(b2 & 0x3F)]));
        } else {
            out.push('=');
        }
    }
    out
}

const fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// Decodes standard or URL-safe base64, with or without padding. Returns `None` on any
/// byte outside the alphabet.
fn base64_decode(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3 + 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in input {
        if byte == b'=' {
            break;
        }
        let value = base64_value(byte)?;
        acc = (acc << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            // The mask keeps the value within a byte, so the cast cannot truncate.
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::VtScreen;

    fn payload(seq: &str) -> &[u8] {
        let body = seq
            .strip_prefix("\x1b]7501;")
            .expect("sequence starts with OSC 7501");
        let body = body
            .strip_suffix("\x1b\\")
            .or_else(|| body.strip_suffix('\x07'))
            .expect("sequence is terminated");
        body.as_bytes()
    }

    #[test]
    fn encodes_vapor_reports_in_the_key_value_wire_format() {
        assert_eq!(
            encode_osc_7501(ProgramStatus::Idle, ""),
            "\x1b]7501;state=idle:app=vapor\x1b\\"
        );
        // base64("Running tests")
        assert_eq!(
            encode_osc_7501(ProgramStatus::Working, "Running tests"),
            "\x1b]7501;state=working:app=vapor:msg=UnVubmluZyB0ZXN0cw==\x1b\\"
        );
        for status in [
            ProgramStatus::Idle,
            ProgramStatus::Working,
            ProgramStatus::Blocked,
            ProgramStatus::Done,
            ProgramStatus::Error,
        ] {
            let encoded = encode_osc_7501(status, "All green");
            let frame = parse_osc_7501_payload(payload(&encoded)).expect("round trip");
            assert_eq!(
                frame,
                StatusFrame::Report(StatusReport::from_vapor(status, "All green"))
            );
        }
    }

    /// Byte-for-byte captures of what the provider CLIs emit at a folder-trust prompt.
    #[test]
    fn parses_native_reports_from_claude_codex_and_antigravity() {
        let claude = b"state=blocked:app=claude-code:kind=permission:msg=dHJ1c3QgdGhpcyBmb2xkZXI=";
        assert_eq!(
            parse_osc_7501_payload(claude),
            Some(StatusFrame::Report(StatusReport {
                state: ProgramStatus::Blocked,
                app: "claude-code".into(),
                kind: Some(BlockedKind::Permission),
                id: None,
                progress: None,
                title: None,
                message: Some("trust this folder".into()),
            }))
        );

        let codex = b"state=idle:app=codex";
        assert_eq!(
            parse_osc_7501_payload(codex),
            Some(StatusFrame::Report(StatusReport {
                state: ProgramStatus::Idle,
                app: "codex".into(),
                kind: None,
                id: None,
                progress: None,
                title: None,
                message: None,
            }))
        );

        // Antigravity orders `kind` before `app` and uses unpadded base64 with `/`.
        let agy_trust =
            b"state=blocked:kind=permission:app=antigravity:msg=VHJ1c3QgdGhpcyBmb2xkZXI/";
        let Some(StatusFrame::Report(report)) = parse_osc_7501_payload(agy_trust) else {
            panic!("expected a report");
        };
        assert_eq!(report.kind, Some(BlockedKind::Permission));
        assert_eq!(report.app, "antigravity");
        assert_eq!(report.message.as_deref(), Some("Trust this folder?"));

        let agy_auth = b"state=blocked:kind=auth:app=antigravity:msg=U2lnbiBpbiByZXF1aXJlZA==";
        let Some(StatusFrame::Report(report)) = parse_osc_7501_payload(agy_auth) else {
            panic!("expected a report");
        };
        assert_eq!(report.kind, Some(BlockedKind::Auth));
        assert_eq!(report.message.as_deref(), Some("Sign in required"));
    }

    #[test]
    fn parses_query_clear_and_ignores_capability_replies_and_garbage() {
        assert_eq!(parse_osc_7501_payload(b"?"), Some(StatusFrame::Query));
        assert_eq!(
            parse_osc_7501_payload(b"state=clear"),
            Some(StatusFrame::Clear { id: None })
        );
        assert_eq!(
            parse_osc_7501_payload(b"state=clear:id=turn-7"),
            Some(StatusFrame::Clear {
                id: Some("turn-7".into())
            })
        );
        assert_eq!(
            parse_osc_7501_payload(
                b"?:states=idle,working,done,blocked,error:kinds=permission,question,auth"
            ),
            None
        );
        assert_eq!(parse_osc_7501_payload(b""), None);
        assert_eq!(parse_osc_7501_payload(b"working;legacy"), None);
        assert_eq!(parse_osc_7501_payload(b"state=sideways:app=x"), None);
        assert_eq!(parse_osc_7501_payload(&[0xFF, 0xFE]), None);
    }

    #[test]
    fn kind_is_only_kept_for_blocked_and_progress_is_clamped() {
        let Some(StatusFrame::Report(report)) =
            parse_osc_7501_payload(b"state=working:app=x:kind=permission:progress=250")
        else {
            panic!("expected a report");
        };
        assert_eq!(report.kind, None);
        assert_eq!(report.progress, Some(100), "out-of-range progress clamps");

        let Some(StatusFrame::Report(report)) =
            parse_osc_7501_payload(b"state=working:app=x:progress=-3")
        else {
            panic!("expected a report");
        };
        assert_eq!(report.progress, None);

        let Some(StatusFrame::Report(report)) =
            parse_osc_7501_payload(b"state=blocked:app=x:kind=question:progress=120")
        else {
            panic!("expected a report");
        };
        assert_eq!(report.kind, Some(BlockedKind::Question));
        assert_eq!(report.progress, Some(100));
    }

    #[test]
    fn decoded_messages_are_stripped_of_control_bytes_and_bounded() {
        let dirty = base64_encode(b"ok\x00\x07\x1b[31m\r\nnext\x7f");
        let frame = parse_osc_7501_payload(format!("state=error:app=x:msg={dirty}").as_bytes());
        let Some(StatusFrame::Report(report)) = frame else {
            panic!("expected a report");
        };
        assert_eq!(report.message.as_deref(), Some("ok[31m  next"));

        let long = base64_encode("é".repeat(MAX_MESSAGE_CHARS * 2).as_bytes());
        let frame = parse_osc_7501_payload(format!("state=idle:msg={long}").as_bytes());
        let Some(StatusFrame::Report(report)) = frame else {
            panic!("expected a report");
        };
        assert_eq!(
            report.message.map(|m| m.chars().count()),
            Some(MAX_MESSAGE_CHARS)
        );
    }

    #[test]
    fn encoded_messages_cannot_break_out_of_the_sequence() {
        let dirty = "ok\x00\x07\x1b\\bad\r\n\t\x7f\u{009b}end";
        let encoded = encode_osc_7501(ProgramStatus::Working, dirty);
        assert!(encoded.ends_with("\x1b\\"));
        // Only the opening ESC and the closing ST ESC may exist.
        assert_eq!(encoded.bytes().filter(|&b| b == 0x1B).count(), 2);
        assert!(!encoded.contains('\x07'));
        let Some(StatusFrame::Report(report)) = parse_osc_7501_payload(payload(&encoded)) else {
            panic!("expected a report");
        };
        assert_eq!(report.message.as_deref(), Some("ok\\badend"));
    }

    #[test]
    fn control_only_message_omits_the_msg_field() {
        let encoded = encode_osc_7501(ProgramStatus::Idle, "\x07\x1b\r\n\x00");
        assert_eq!(encoded, "\x1b]7501;state=idle:app=vapor\x1b\\");
    }

    #[test]
    fn base64_round_trips_all_tail_lengths() {
        for len in 0..=9usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 200) as u8).collect();
            let encoded = base64_encode(&data);
            assert_eq!(base64_decode(encoded.as_bytes()), Some(data.clone()));
            let unpadded = encoded.trim_end_matches('=');
            assert_eq!(base64_decode(unpadded.as_bytes()), Some(data));
        }
        assert_eq!(base64_decode(b"a b"), None);
    }

    #[test]
    fn feeding_encoded_osc_to_vt_screen_is_invisible() {
        let mut screen = VtScreen::new(4, 40, 4);
        let seq = encode_osc_7501(ProgramStatus::Working, "compiling\x07\x1b[31m");
        screen.feed(seq.as_bytes());
        assert_eq!(screen.screen_epoch, 0);
        assert_eq!(screen.tail_text(4), "");
    }
}
