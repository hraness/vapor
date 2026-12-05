//! Row helpers shared by the provider screen readers.
//!
//! The readers work on the screen's rows as text. Nothing here searches a screen for a
//! phrase: every helper answers a question about one row, and the readers decide which rows
//! are the client's own by where they sit.

/// Columns a character takes in a terminal: zero for combining and zero-width characters,
/// two for East Asian wide and emoji, one otherwise.
pub(crate) const fn display_width(ch: char) -> usize {
    let u = ch as u32;
    if matches!(
        u,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x20D0..=0x20FF
            | 0x200B..=0x200D
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
    ) {
        return 0;
    }
    if matches!(
        u,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3040..=0x33BF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
    ) {
        return 2;
    }
    1
}

/// The columns `text` takes as the client measured it when it wrapped its rows.
pub(crate) fn text_width(text: &str) -> usize {
    text.chars().map(display_width).sum()
}

/// The furthest column `text` can reach. [`crate::VtScreen`] stores one character per cell
/// whatever its width, so a row is as wide as its character count there and as wide as its
/// display width in the client's own arithmetic. A check for text that reaches the
/// terminal's edge takes the larger of the two.
pub(crate) fn reach(text: &str) -> usize {
    text_width(text).max(text.chars().count())
}

/// Leading spaces of a row.
pub(crate) fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

pub(crate) fn is_blank(line: &str) -> bool {
    line.trim().is_empty()
}

/// Whether `hay` contains `needle`, ignoring ASCII case. `needle` is ASCII. Allocation-free:
/// the classifiers run on every output chunk.
pub(crate) fn contains_ci(hay: &str, needle: &str) -> bool {
    let (hay, needle) = (hay.as_bytes(), needle.as_bytes());
    needle.is_empty()
        || hay
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Whether `text` starts with `prefix`, ignoring ASCII case. `prefix` is ASCII.
pub(crate) fn starts_with_ci(text: &str, prefix: &str) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// A row without the vertical edges of a box drawn around it.
pub(crate) fn strip_box_frame(line: &str) -> &str {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix(['│', '┃']) {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_suffix(['│', '┃']) {
        s = rest.trim_end();
    }
    s
}

/// A row of rules and box corners only.
pub(crate) fn is_decorative(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed.chars().all(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '─' | '━'
                        | '═'
                        | '▔'
                        | '▁'
                        | '┌'
                        | '┐'
                        | '└'
                        | '┘'
                        | '│'
                        | '╭'
                        | '╮'
                        | '╰'
                        | '╯'
                        | '├'
                        | '┤'
                        | '┬'
                        | '┴'
                        | '┼'
                        | '-'
                )
        })
}

/// A row read as one choice of a menu.
pub(crate) struct MenuOption<'a> {
    /// The number the choice carries, `1. Label` or `[1] Label`.
    pub digit: Option<usize>,
    pub label: &'a str,
}

/// The headings of the dialogs a client asks with. A heading is never one of its choices.
fn is_dialog_heading(line: &str) -> bool {
    const HEADINGS: [&str; 8] = [
        "do you trust the files in this folder",
        "do you trust this directory",
        "trust this directory",
        "quick safety check: is this a project you trust",
        "do you want to proceed",
        "approve command",
        "allow this action",
        "would you like to run the following command",
    ];
    let line = line.trim_end_matches(['?', ':']);
    HEADINGS
        .iter()
        .any(|heading| line.eq_ignore_ascii_case(heading))
}

/// A row that reads as a menu choice: an optional pointer, then a number or a label that
/// opens the way a dialog's choices do. `row` has no box frame around it.
pub(crate) fn menu_option(row: &str) -> Option<MenuOption<'_>> {
    if row.ends_with(['?', ':']) && is_dialog_heading(row) {
        return None;
    }
    let mut rest = row.trim();
    if let Some(after) = rest.strip_prefix(['❯', '›', '>', '•', '→']) {
        rest = after.trim_start();
        if rest.is_empty() {
            return None;
        }
    }
    let mut digit = None;
    if let Some((number, label)) = rest.split_once(". ")
        && number.len() == 1
        && let Some(n) = number.chars().next().and_then(|c| c.to_digit(10))
        && n >= 1
    {
        digit = Some(n as usize);
        rest = label.trim();
    } else if let Some((number, label)) = rest
        .strip_prefix('[')
        .and_then(|inner| inner.split_once(']'))
        && number.len() == 1
        && let Some(n) = number.chars().next().and_then(|c| c.to_digit(10))
        && n >= 1
    {
        digit = Some(n as usize);
        rest = label.trim();
    }
    let first_word = rest
        .split(|c: char| !c.is_alphabetic())
        .next()
        .unwrap_or_default();
    let opens_like_a_choice = digit.is_some()
        || ["yes", "no", "allow", "deny", "approve", "reject"]
            .iter()
            .any(|word| first_word.eq_ignore_ascii_case(word))
        || [
            "stop and wait",
            "switch to usage",
            "buy extra",
            "upgrade plan",
        ]
        .iter()
        .any(|opening| starts_with_ci(rest, opening));
    opens_like_a_choice.then_some(MenuOption { digit, label: rest })
}

/// Words that tell which keys answer a dialog. A status row that shows one is a dialog's.
pub(crate) fn is_dialog_hint(line: &str) -> bool {
    [
        "enter to confirm",
        "enter to select",
        "esc to cancel",
        "press enter to continue",
        "[y/n]",
        "(y/n)",
    ]
    .iter()
    .any(|hint| contains_ci(line, hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths_follow_the_terminal_and_the_grid() {
        assert_eq!(text_width("abc"), 3);
        assert_eq!(text_width("日本"), 4);
        assert_eq!(text_width("a\u{200c}b"), 2);
        // The grid keeps a zero-width character in a cell of its own.
        assert_eq!(reach("a\u{200c}b"), 3);
        assert_eq!(reach("日本"), 4);
        assert_eq!(indent("   x "), 3);
    }

    #[test]
    fn case_is_ignored_without_allocating() {
        assert!(contains_ci(
            "Press ESC to Interrupt now",
            "esc to interrupt"
        ));
        assert!(!contains_ci("esc to", "esc to interrupt"));
        assert!(contains_ci("anything", ""));
        assert!(starts_with_ci("GPT-6 high", "gpt-"));
        assert!(!starts_with_ci("GP", "gpt-"));
        // A prefix that would end inside a multi-byte character is not a match.
        assert!(!starts_with_ci("gp…", "gpt-"));
    }

    #[test]
    fn menu_choices_are_numbered_or_open_like_an_answer() {
        assert_eq!(menu_option("❯ 1. Yes").and_then(|o| o.digit), Some(1));
        assert_eq!(
            menu_option("  2. No, exit").map(|o| o.label),
            Some("No, exit")
        );
        assert_eq!(menu_option("[3] Deny").and_then(|o| o.digit), Some(3));
        assert!(menu_option("Allow once").is_some());
        assert!(menu_option("Stop and wait").is_some());
        assert!(menu_option("Approve command?").is_none());
        assert!(menu_option("An ordinary sentence.").is_none());
        assert!(menu_option("❯").is_none());
        assert!(menu_option("10. Tenth").is_none());
        assert!(menu_option("0. Dismiss").is_none());
    }

    #[test]
    fn frames_and_rules_are_not_text() {
        assert_eq!(strip_box_frame("│ ❯ │"), "❯");
        assert_eq!(strip_box_frame("  plain  "), "plain");
        assert!(is_decorative("╭────────╮"));
        assert!(is_decorative("────────"));
        assert!(!is_decorative("── title ──"));
        assert!(!is_decorative(""));
    }
}
