//! Follows the window title a wrapped client sets on its terminal (`OSC 0` and `OSC 2`).
//!
//! Clients keep that title current with what they are working on, which makes it the best
//! live name for a session. They also animate a status glyph in front of it several times
//! a second, so the title is reported without the glyph, only when it changes, and never
//! more often than a set pause.

use std::time::{Duration, Instant};

/// Bytes kept of one title. Longer ones are dropped: no client sets them on purpose.
const MAX_TITLE_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scan {
    Ground,
    /// After `ESC`.
    Escape,
    /// Inside `ESC ]`, collecting the payload.
    Osc,
    /// Inside an OSC, after an `ESC` that may begin its terminator `ESC \`.
    OscEscape,
}

/// Scans a client's output for window titles and decides when one is worth reporting.
#[derive(Debug)]
pub struct TitleWatch {
    scan: Scan,
    payload: Vec<u8>,
    overflowed: bool,
    latest: Option<String>,
    reported: Option<String>,
    last_report: Option<Instant>,
    pause: Duration,
}

impl TitleWatch {
    /// Reports a changed title at most once per `pause`.
    #[must_use]
    pub fn new(pause: Duration) -> Self {
        Self {
            scan: Scan::Ground,
            payload: Vec::new(),
            overflowed: false,
            latest: None,
            reported: None,
            last_report: None,
            pause,
        }
    }

    /// Takes in a chunk of the client's output. Sequences may span chunks.
    pub fn feed(&mut self, chunk: &[u8]) {
        let mut rest = chunk;
        while !rest.is_empty() {
            if self.scan == Scan::Ground {
                // Nearly all output is not an escape sequence: skip to the next `ESC`.
                match rest.iter().position(|&b| b == 0x1b) {
                    Some(at) => {
                        self.scan = Scan::Escape;
                        rest = &rest[at + 1..];
                    }
                    None => return,
                }
                continue;
            }
            let byte = rest[0];
            rest = &rest[1..];
            match self.scan {
                Scan::Ground => {}
                Scan::Escape => {
                    self.scan = match byte {
                        b']' => {
                            self.payload.clear();
                            self.overflowed = false;
                            Scan::Osc
                        }
                        0x1b => Scan::Escape,
                        _ => Scan::Ground,
                    };
                }
                Scan::Osc => match byte {
                    0x07 => self.finish(),
                    0x1b => self.scan = Scan::OscEscape,
                    _ if self.payload.len() < MAX_TITLE_BYTES => self.payload.push(byte),
                    _ => self.overflowed = true,
                },
                Scan::OscEscape => {
                    if byte == b'\\' {
                        self.finish();
                    } else {
                        // Not a terminator: the sequence was cut short by another escape.
                        self.scan = if byte == b']' {
                            self.payload.clear();
                            self.overflowed = false;
                            Scan::Osc
                        } else if byte == 0x1b {
                            Scan::Escape
                        } else {
                            Scan::Ground
                        };
                    }
                }
            }
        }
    }

    /// Ends the OSC being collected, keeping it when it sets the window title.
    fn finish(&mut self) {
        self.scan = Scan::Ground;
        if self.overflowed {
            return;
        }
        let Some(title) = self
            .payload
            .strip_prefix(b"0;")
            .or_else(|| self.payload.strip_prefix(b"2;"))
        else {
            return;
        };
        let title = String::from_utf8_lossy(title);
        let title = vapor_core::strip_status_glyph(&title);
        // A client clears the title when it exits; that is not a new name.
        if !title.is_empty() {
            self.latest = Some(title.to_string());
        }
    }

    /// The title to report now, if it changed since the last report and the pause is over.
    pub fn take_due(&mut self, now: Instant) -> Option<String> {
        if self.latest == self.reported {
            return None;
        }
        if self
            .last_report
            .is_some_and(|at| now.duration_since(at) < self.pause)
        {
            return None;
        }
        self.reported.clone_from(&self.latest);
        self.last_report = Some(now);
        self.latest.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch() -> TitleWatch {
        TitleWatch::new(Duration::from_secs(2))
    }

    #[test]
    fn reads_titles_ended_by_bel_or_st_and_drops_the_status_glyph() {
        let mut w = watch();
        let t0 = Instant::now();
        w.feed("plain output \x1b[31mred\x1b[0m \x1b]0;✳ Claude Code\x07more".as_bytes());
        assert_eq!(w.take_due(t0).as_deref(), Some("Claude Code"));
        w.feed("\x1b]2;◐ Ok reply\x1b\\".as_bytes());
        // Inside the pause nothing is reported; after it, the newest title is.
        assert_eq!(w.take_due(t0 + Duration::from_millis(500)), None);
        w.feed("\x1b]0;◑ Router lint\x07".as_bytes());
        assert_eq!(
            w.take_due(t0 + Duration::from_secs(2)).as_deref(),
            Some("Router lint")
        );
    }

    #[test]
    fn an_animated_glyph_alone_is_not_a_change() {
        let mut w = watch();
        let t0 = Instant::now();
        w.feed("\x1b]0;⠙ tidy the changelog | vapor\x07".as_bytes());
        assert_eq!(
            w.take_due(t0).as_deref(),
            Some("tidy the changelog | vapor")
        );
        for (n, glyph) in ["⠹", "⠸", "⠼", "⠴"].iter().enumerate() {
            w.feed(format!("\x1b]0;{glyph} tidy the changelog | vapor\x07").as_bytes());
            assert_eq!(w.take_due(t0 + Duration::from_secs(3 + n as u64)), None);
        }
    }

    #[test]
    fn titles_split_across_chunks_are_read_and_other_sequences_ignored() {
        let mut w = watch();
        for chunk in ["\x1b", "]0;Spl", "it title", "\x1b", "\\"] {
            w.feed(chunk.as_bytes());
        }
        assert_eq!(w.take_due(Instant::now()).as_deref(), Some("Split title"));

        let mut w = watch();
        // A status report, a hyperlink, an icon-name-only title and a clear on exit.
        w.feed(b"\x1b]7501;state=working\x07\x1b]8;;https://example.com\x07link\x1b]8;;\x07");
        w.feed(b"\x1b]1;icon name\x07\x1b]0;\x07");
        assert_eq!(w.take_due(Instant::now()), None);

        // An OSC cut short by a new one does not swallow it.
        w.feed(b"\x1b]0;broken\x1b]2;Whole\x07");
        assert_eq!(w.take_due(Instant::now()).as_deref(), Some("Whole"));
    }

    #[test]
    fn an_oversized_title_is_dropped_whole() {
        let mut w = watch();
        let mut stream = b"\x1b]0;".to_vec();
        stream.extend(std::iter::repeat_n(b'x', MAX_TITLE_BYTES + 10));
        stream.push(0x07);
        w.feed(&stream);
        assert_eq!(w.take_due(Instant::now()), None);
        w.feed(b"\x1b]0;Fine\x07");
        assert_eq!(w.take_due(Instant::now()).as_deref(), Some("Fine"));
    }
}
