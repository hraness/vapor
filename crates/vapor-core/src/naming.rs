//! Session naming: what to call a task as its work unfolds.
//!
//! A task starts out named after its prompt (or its folder, for a session started by hand).
//! The wrapped client keeps a better name itself: the title it sets on its terminal window,
//! which follows the work. This module turns that raw title into a name worth showing, and
//! is the built-in `name_task` behavior a plugin can replace.

use serde::{Deserialize, Serialize};

/// The longest automatic title, in characters. Longer ones are cut at a word.
pub const MAX_TITLE_CHARS: usize = 48;

/// The longest title a person or a plugin may set, in characters.
pub const MAX_PINNED_TITLE_CHARS: usize = 80;

/// What a namer has to go on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameSignals {
    /// The window title the client last set, without its leading status glyph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<String>,
    /// The prompt the task was dispatched with; empty for a session started by hand.
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub cwd: String,
    /// The task's one-line status, such as "Running on claude:work".
    #[serde(default)]
    pub headline: String,
    /// The task's state: launching, working, waiting, idle, exited or failed.
    #[serde(default)]
    pub state: String,
}

/// Names a terminal title can carry that say nothing about the work.
const APP_NAMES: &[&str] = &[
    "claude code",
    "claude",
    "codex",
    "openai codex",
    "antigravity",
    "agy",
    "vapor",
];

/// Removes the status glyph clients put in front of their window title ("✳ ", "◐ ", "⠙ "):
/// a first word without a single letter or digit, followed by more.
#[must_use]
pub fn strip_status_glyph(raw: &str) -> &str {
    let mut rest = raw.trim();
    for _ in 0..2 {
        let Some((first, tail)) = rest.split_once(char::is_whitespace) else {
            break;
        };
        if first.chars().any(char::is_alphanumeric) || tail.trim().is_empty() {
            break;
        }
        rest = tail.trim_start();
    }
    rest
}

/// Collapses whitespace and drops control characters.
fn squash(raw: &str) -> String {
    raw.split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Cuts `title` to `max` characters, at a word when one ends in the second half.
fn cut(title: &str, max: usize) -> String {
    if title.chars().count() <= max {
        return title.to_string();
    }
    let keep: String = title.chars().take(max.saturating_sub(1)).collect();
    let at_word = keep
        .rfind(' ')
        .filter(|&at| keep[..at].chars().count() >= max / 2)
        .map_or(keep.as_str(), |at| &keep[..at]);
    format!(
        "{}…",
        at_word.trim_end_matches([' ', ',', ';', ':', '-', '|'])
    )
}

fn folder_of(cwd: &str) -> &str {
    cwd.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

/// Turns the window title a client set into a task name, or `None` when the title says
/// nothing about the work (empty, the app's own name, the folder).
#[must_use]
pub fn clean_terminal_title(raw: &str, cwd: &str) -> Option<String> {
    let squashed = squash(raw);
    let mut title = strip_status_glyph(&squashed);
    let folder = folder_of(cwd);
    // Codex appends the folder: "<thread name> | <folder>".
    if !folder.is_empty()
        && let Some(head) = title.strip_suffix(folder)
        && let Some(head) = head.trim_end().strip_suffix('|')
    {
        title = head.trim_end();
    }
    if title.is_empty()
        || !title.chars().any(char::is_alphanumeric)
        || title == folder
        || title == cwd.trim_end_matches('/')
        || APP_NAMES.iter().any(|app| title.eq_ignore_ascii_case(app))
    {
        return None;
    }
    Some(cut(title, MAX_TITLE_CHARS))
}

/// Tidies a title a person or a plugin chose: one line, no control characters, bounded.
/// `None` when nothing is left.
#[must_use]
pub fn tidy_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let squashed = squash(line);
    (!squashed.is_empty()).then(|| cut(&squashed, MAX_PINNED_TITLE_CHARS))
}

/// The built-in namer (`builtin:session-namer`): the client's own window title, cleaned.
/// `None` keeps the task's current name.
#[must_use]
pub fn builtin_session_name(signals: &NameSignals) -> Option<String> {
    clean_terminal_title(signals.terminal_title.as_deref()?, &signals.cwd)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_status_glyph_clients_animate() {
        for raw in [
            "✳ Fix the router",
            "◐ Fix the router",
            "⠙ Fix the router",
            "Fix the router",
        ] {
            assert_eq!(strip_status_glyph(raw), "Fix the router", "{raw}");
        }
        assert_eq!(strip_status_glyph("✳"), "✳");
        assert_eq!(strip_status_glyph("3 things to fix"), "3 things to fix");
        assert_eq!(strip_status_glyph("· ⠙ Two glyphs"), "Two glyphs");
    }

    #[test]
    fn claude_code_titles_become_names_and_its_own_name_does_not() {
        let cwd = "/Users/dev/src/vapor";
        assert_eq!(clean_terminal_title("✳ Claude Code", cwd), None);
        assert_eq!(clean_terminal_title("Claude Code", cwd), None);
        assert_eq!(clean_terminal_title("", cwd), None);
        assert_eq!(
            clean_terminal_title("◐ Ok reply", cwd).as_deref(),
            Some("Ok reply")
        );
    }

    #[test]
    fn codex_titles_lose_the_folder_and_a_bare_folder_is_no_name() {
        let cwd = "/Users/dev/src/vapor/";
        assert_eq!(clean_terminal_title("⠹ vapor", cwd), None);
        assert_eq!(clean_terminal_title("vapor", cwd), None);
        assert_eq!(
            clean_terminal_title("⠋ tidy the changelog | vapor", cwd).as_deref(),
            Some("tidy the changelog")
        );
        // Another folder's name is part of the title.
        assert_eq!(
            clean_terminal_title("compare with | other", cwd).as_deref(),
            Some("compare with | other")
        );
    }

    #[test]
    fn long_titles_are_cut_at_a_word() {
        let raw = "reply with just the word ok, nothing else at all and then stop please";
        let cut = clean_terminal_title(raw, "/tmp/work").expect("a name");
        assert_eq!(cut, "reply with just the word ok, nothing else at…");
        assert!(cut.chars().count() <= MAX_TITLE_CHARS);
        let one_word = "x".repeat(200);
        let cut = clean_terminal_title(&one_word, "/tmp/work").expect("a name");
        assert_eq!(cut.chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn control_characters_and_runs_of_space_are_removed() {
        assert_eq!(
            clean_terminal_title("  Fix\tthe \u{1b}[31m  router\u{7} ", "/x").as_deref(),
            Some("Fix the [31m router")
        );
        assert_eq!(
            tidy_title("\n  My   session \nsecond line").as_deref(),
            Some("My session")
        );
        assert_eq!(tidy_title(" \n\t "), None);
        assert_eq!(
            tidy_title(&"word ".repeat(40)).map(|t| t.chars().count() <= MAX_PINNED_TITLE_CHARS),
            Some(true)
        );
    }

    #[test]
    fn the_built_in_namer_keeps_the_current_name_without_a_title() {
        let mut signals = NameSignals {
            prompt: "fix the router".into(),
            cwd: "/Users/dev/src/vapor".into(),
            ..NameSignals::default()
        };
        assert_eq!(builtin_session_name(&signals), None);
        signals.terminal_title = Some("Router lint cleanup".into());
        assert_eq!(
            builtin_session_name(&signals).as_deref(),
            Some("Router lint cleanup")
        );
        signals.terminal_title = Some("Claude Code".into());
        assert_eq!(builtin_session_name(&signals), None);
    }
}
