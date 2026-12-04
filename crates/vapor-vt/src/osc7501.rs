use std::fmt;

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
}

impl fmt::Display for ProgramStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Strips all C0/C1/DEL control characters (including BEL `0x07`, ESC `0x1B`, CR, LF, NUL)
/// from an OSC payload message so it cannot prematurely terminate or inject sequences.
#[must_use]
pub fn sanitize_osc_message(message: &str) -> String {
    message.chars().filter(|c| !c.is_control()).collect()
}

/// Encodes an `OSC 7501` Program Status Protocol sequence terminated with ST (`\x1b\\`).
///
/// Format:
/// - Empty (or control-only) message: `\x1b]7501;<status>\x1b\\`
/// - Non-empty sanitized message: `\x1b]7501;<status>;<sanitized>\x1b\\`
#[must_use]
pub fn encode_osc_7501(status: ProgramStatus, message: &str) -> String {
    let sanitized = sanitize_osc_message(message);
    if sanitized.is_empty() {
        format!("\x1b]7501;{}\x1b\\", status.as_str())
    } else {
        format!("\x1b]7501;{};{sanitized}\x1b\\", status.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::VtScreen;

    #[test]
    fn encodes_all_statuses_with_st_terminator() {
        let cases = [
            (ProgramStatus::Idle, "", "\x1b]7501;idle\x1b\\"),
            (
                ProgramStatus::Working,
                "Running tests",
                "\x1b]7501;working;Running tests\x1b\\",
            ),
            (
                ProgramStatus::Blocked,
                "Waiting for approval",
                "\x1b]7501;blocked;Waiting for approval\x1b\\",
            ),
            (
                ProgramStatus::Done,
                "All green",
                "\x1b]7501;done;All green\x1b\\",
            ),
            (
                ProgramStatus::Error,
                "Build failed",
                "\x1b]7501;error;Build failed\x1b\\",
            ),
        ];

        for (status, msg, expected) in cases {
            assert_eq!(encode_osc_7501(status, msg), expected);
        }
    }

    #[test]
    fn strips_control_bytes_bel_esc_and_c1() {
        let dirty = "ok\x00\x07\x1b\\bad\r\n\t\x7f\u{009b}end";
        let encoded = encode_osc_7501(ProgramStatus::Working, dirty);
        assert_eq!(encoded, "\x1b]7501;working;ok\\badend\x1b\\");
        assert!(encoded.ends_with("\x1b\\"));
        // Only the opening ESC (index 0) and closing ST ESC (len - 2) may exist.
        assert_eq!(encoded.bytes().filter(|&b| b == 0x1B).count(), 2);
        assert!(!encoded.contains('\x07'));
    }

    #[test]
    fn control_only_message_omits_trailing_semicolon() {
        let encoded = encode_osc_7501(ProgramStatus::Idle, "\x07\x1b\r\n\x00");
        assert_eq!(encoded, "\x1b]7501;idle\x1b\\");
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
