//! Antigravity (`agy`) screens, recognised by where their rows sit.
//!
//! Every control `agy` waits on is the last thing on its screen: the folder question and
//! the command approval end in their key row, and the composer sits between two rules above
//! the footer. Messages in the scrollback cannot be the last control on the screen.
//!
//! No rule here needs ink: every one is about which rows are where.

/// Rows of the screen's tail a control is read from.
const TAIL_ROWS: usize = 20;

const ACCEPT: &str = "Yes, I trust this folder";
const DECLINE: &str = "No, exit";
const TRUST: &str = "Do you trust the contents of this project?";
const LOCATION: &str = "Accessing workspace:";
const FOLDER_KEYS: &str = "↑/↓ Navigate · enter Confirm";
const RUN: &str = "Yes, run command";
const CANCEL: &str = "No, cancel";

const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// The last rows with text, trimmed, top to bottom, and where they start in the array: a
/// screen with fewer rows leaves the front unused.
fn tail(lines: &[String]) -> ([&str; TAIL_ROWS], usize) {
    let mut rows = [""; TAIL_ROWS];
    let mut at = TAIL_ROWS;
    for line in lines.iter().rev() {
        let row = line.trim();
        if row.is_empty() {
            continue;
        }
        at -= 1;
        rows[at] = row;
        if at == 0 {
            break;
        }
    }
    (rows, at)
}

/// `auto · Gemini 4 Carbon · medium`: the mode, the model and its effort, right-aligned on
/// the footer row.
fn model_footer(row: &str) -> bool {
    let Some((prefix, last)) = row.rsplit_once(" · ") else {
        return false;
    };
    let (mode, model) = if EFFORTS.contains(&last) {
        let Some((mode, model)) = prefix.rsplit_once(" · ") else {
            return false;
        };
        (mode, model)
    } else {
        (prefix, last)
    };
    let native_mode = matches!(
        mode.split_whitespace().next_back(),
        Some("auto" | "plan" | "accept-edits")
    );
    !model.is_empty()
        && (native_mode
            || model.starts_with("Gemini ")
            || model.starts_with("Claude ")
            || model.starts_with("GPT "))
}

/// The folder question as `agy` draws it.
pub(crate) struct FolderReading<'a> {
    pub folder: &'a str,
    pub selected: usize,
}

/// The index of the choice that trusts. `agy` draws it first.
pub(crate) const FOLDER_ACCEPT: usize = 0;

/// The folder question, when it is the last thing on the screen: the client's own two
/// choices with one pointer, its key row under them, and above them its heading and the one
/// row that names the folder. A name that reaches the terminal's last column may have been
/// cut off, and a name on two rows is not read.
pub(crate) fn folder_question(
    lines: &[String],
    columns: Option<usize>,
) -> Option<FolderReading<'_>> {
    let (rows, from) = tail(lines);
    let rows = &rows[from..];
    let footer = rows.last().is_some_and(|row| model_footer(row));
    let rows = &rows[..rows.len() - usize::from(footer)];
    let [.., yes, no, FOLDER_KEYS] = rows else {
        return None;
    };
    let selected = match (*yes, *no) {
        ("> Yes, I trust this folder", DECLINE) => 0,
        (ACCEPT, "> No, exit") => 1,
        _ => return None,
    };
    let heading = rows.iter().position(|row| *row == TRUST)?;
    let location = rows[..heading].iter().rposition(|row| *row == LOCATION)?;
    let [name] = &rows[location + 1..heading] else {
        return None;
    };
    if columns.is_some_and(|width| crate::rows::reach(name) >= width) {
        return None;
    }
    Some(FolderReading {
        folder: name,
        selected,
    })
}

/// The command approval, when it is the last thing on the screen: the client's question
/// under the command it asks about, its own four choices numbered from one with one
/// pointer, its key row and the working footer. Any other menu, and this one with a choice
/// missing or reworded, is not read.
pub(crate) fn command_approval(lines: &[String]) -> bool {
    let (rows, from) = tail(lines);
    let [body @ .., hint, footer] = &rows[from..] else {
        return false;
    };
    if !hint.starts_with("↑/↓ Navigate · tab Amend") || !footer.starts_with("esc to cancel") {
        return false;
    }
    let Some(question) = body.iter().rposition(|row| *row == "Run this command?") else {
        return false;
    };
    if !body[..question].contains(&"Requesting permission for:") {
        return false;
    }
    let mut options = 0;
    let mut selected = false;
    for row in &body[question + 1..] {
        let (active, row) = row
            .strip_prefix("> ")
            .map_or((false, *row), |rest| (true, rest));
        let Some((digit, label)) = row.split_once(". ") else {
            if options == 2 || options == 3 {
                continue; // One of the explanatory persistent labels wrapped.
            }
            return false;
        };
        let expected = match options {
            0 => label == RUN,
            1 => label.starts_with("Yes, and always allow in this conversation"),
            2 => label.starts_with("Yes, and always allow for commands"),
            3 => label == CANCEL,
            _ => false,
        };
        if !expected || digit.parse::<usize>().ok() != Some(options + 1) {
            return false;
        }
        if active && std::mem::replace(&mut selected, true) {
            return false;
        }
        options += 1;
    }
    selected && options == 4
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Composer {
    Empty,
    Draft,
    Working,
}

fn rule(row: &str) -> bool {
    row.chars().take(12).count() == 12 && row.chars().all(|c| c == '─')
}

/// The composer at the bottom of the screen. Requires both rules around the active input
/// and, for an empty one, the client's footer. Messages rendered in the scrollback cannot
/// be the last composer on the current screen.
pub(crate) fn composer(lines: &[String]) -> Option<Composer> {
    let end = lines.iter().rposition(|row| !row.trim().is_empty())? + 1;
    let rows = &lines[end.saturating_sub(TAIL_ROWS)..end];
    let footer = rows.last()?.trim();
    let shortcuts = footer.starts_with("? for shortcuts");
    let working = footer.starts_with("esc to cancel");
    let shown_footer = shortcuts || working || model_footer(footer);
    let [body @ .., end] = &rows[..rows.len() - usize::from(shown_footer)] else {
        return None;
    };
    if !rule(end.trim()) {
        return None;
    }
    let top = body.iter().rposition(|row| rule(row.trim()))?;
    let input = &body[top + 1..];
    let line = input.first()?.trim().strip_prefix('>')?.trim();
    if working {
        return Some(Composer::Working);
    }
    // The client's own hint for an empty editor, which can wrap onto further rows.
    let placeholder = shortcuts && {
        let words = std::iter::once(line)
            .chain(input.iter().skip(1).map(|row| row.trim()))
            .flat_map(str::split_whitespace);
        [
            "Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
            "Plan mode: research & plan only (shift+tab to cycle)",
            "Accept-edits mode: file edits auto-approved (shift+tab to cycle)",
        ]
        .iter()
        .any(|hint| words.clone().eq(hint.split_whitespace()))
    };
    if (input.len() == 1 && line.is_empty()) || placeholder {
        shown_footer.then_some(Composer::Empty)
    } else {
        Some(Composer::Draft)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────────────────────────";
    const FOOTER: &str = "? for shortcuts                       auto · Gemini 4 Carbon · medium";
    const WORKING: &str = "esc to cancel                         auto · Gemini 4 Carbon · medium";

    fn screen(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| (*row).to_string()).collect()
    }

    fn question() -> Vec<&'static str> {
        vec![
            "Accessing workspace:",
            "",
            "/tmp/vapor-fixture/project",
            "",
            TRUST,
            "",
            "Antigravity CLI requires permission to read, edit, and execute files here.",
            "",
            "> Yes, I trust this folder",
            "  No, exit",
            "",
            "  ↑/↓ Navigate · enter Confirm",
        ]
    }

    fn folder(rows: &[&str]) -> Option<(String, usize)> {
        let rows = screen(rows);
        folder_question(&rows, Some(120)).map(|q| (q.folder.to_string(), q.selected))
    }

    #[test]
    fn the_folder_question_is_the_last_thing_on_the_screen() {
        let live = question();
        assert_eq!(
            folder(&live),
            Some(("/tmp/vapor-fixture/project".to_string(), 0))
        );
        // The model footer can be drawn under it.
        let mut footed = live.clone();
        footed.push("                          auto · Gemini 4 Carbon · medium");
        assert!(folder(&footed).is_some());
        let mut moved = live.clone();
        moved[8] = "  Yes, I trust this folder";
        moved[9] = "> No, exit";
        assert_eq!(folder(&moved).map(|q| q.1), Some(1));

        for (row, text) in [
            // No pointer, two pointers, other labels.
            (8, "  Yes, I trust this folder"),
            (9, "> No, exit"),
            (8, "> Yes, I trust this folder and every subfolder"),
            (8, "> Yes"),
            (9, "  No"),
            (11, "  ↑/↓ Navigate"),
            (4, "Do you trust this project?"),
            (0, "Workspace:"),
            // A wrapped or missing name is not read.
            (3, "/a-second-row"),
            (2, ""),
        ] {
            let mut rows = live.clone();
            rows[row] = text;
            assert_eq!(folder(&rows), None, "{text}");
        }
        // Quoted above the composer, or with anything else drawn under it.
        let mut quoted = live.clone();
        quoted.extend_from_slice(&["", RULE, ">", RULE, FOOTER]);
        assert_eq!(folder(&quoted), None);
        let mut printed = live.clone();
        printed.push("me@host %");
        assert_eq!(folder(&printed), None);
        assert_eq!(folder(&[]), None);

        // A name that reaches the last column may have been cut off.
        let rows = screen(&live);
        assert!(folder_question(&rows, Some(27)).is_some());
        assert!(folder_question(&rows, Some(26)).is_none());
        assert!(folder_question(&rows, None).is_some());
    }

    fn approval() -> Vec<&'static str> {
        vec![
            "● Ran (/usr/bin/printf hello) (ctrl+o to expand)",
            "",
            "Command",
            RULE,
            "",
            "Requesting permission for:",
            "   /usr/bin/printf hello",
            "",
            "Run this command?",
            "> 1. Yes, run command",
            "  2. Yes, and always allow in this conversation for commands that start with '/usr/bin/printf'",
            "  3. Yes, and always allow for commands that start with '/usr/bin/printf' (Persist to",
            "     settings.json)",
            "  4. No, cancel",
            "",
            "  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command",
            WORKING,
        ]
    }

    #[test]
    fn the_command_approval_is_the_clients_exact_menu() {
        let live = approval();
        assert!(command_approval(&screen(&live)));
        let mut moved = live.clone();
        moved[9] = "  1. Yes, run command";
        moved[13] = "> 4. No, cancel";
        assert!(command_approval(&screen(&moved)));

        for (row, text) in [
            (9, "  1. Yes, run command"),
            (10, "> 2. Yes, and always allow in this conversation"),
            (9, "> 1. Yes, run every command"),
            (13, "  4. No"),
            (13, "  3. No, cancel"),
            (8, "Run it?"),
            (5, "Asking about:"),
            (15, "  ↑/↓ Navigate · enter Confirm"),
            (16, FOOTER),
            (12, "     An unexpected row"),
        ] {
            let mut rows = live.clone();
            rows[row] = text;
            if row == 12 {
                // A row between the first two choices belongs to neither.
                rows.swap(10, 12);
            }
            assert!(!command_approval(&screen(&rows)), "{text}");
        }
        // Quoted above the composer.
        let mut quoted = live.clone();
        quoted.truncate(16);
        quoted.extend_from_slice(&["", RULE, ">", RULE, FOOTER]);
        assert!(!command_approval(&screen(&quoted)));
        assert!(!command_approval(&screen(&["Approve command? Yes / No"])));
        assert!(!command_approval(&[]));
    }

    #[test]
    fn the_composer_sits_between_two_rules_above_the_footer() {
        let read = |rows: &[&str]| composer(&screen(rows));
        assert_eq!(read(&[RULE, ">", RULE, FOOTER]), Some(Composer::Empty));
        assert_eq!(
            read(&[
                "> an earlier message",
                "",
                "  The reply.",
                "",
                RULE,
                "> Auto mode: edits & safe commands auto-approved (shift+tab to cycle)",
                RULE,
                FOOTER,
            ]),
            Some(Composer::Empty)
        );
        // A narrow terminal wraps the hint.
        assert_eq!(
            read(&[
                RULE,
                "> Plan mode: research & plan only",
                "  (shift+tab to cycle)",
                RULE,
                "? for shortcuts",
            ]),
            Some(Composer::Empty)
        );
        assert_eq!(
            read(&[RULE, ">", RULE, "    auto · Gemini 4 Carbon · medium"]),
            Some(Composer::Empty)
        );
        assert_eq!(
            read(&["⣷  Generating...", RULE, ">", RULE, WORKING]),
            Some(Composer::Working)
        );
        for draft in [
            &[RULE, "> fix the build", RULE, FOOTER][..],
            &[RULE, ">", "", RULE, FOOTER],
            &[RULE, "> one", "  two", RULE, FOOTER],
            // The hint counts only under the shortcuts footer.
            &[
                RULE,
                "> Plan mode: research & plan only (shift+tab to cycle)",
                RULE,
                "    auto · Gemini 4 Carbon · medium",
            ],
        ] {
            assert_eq!(read(draft), Some(Composer::Draft), "{draft:?}");
        }
        for other in [
            // No footer the client draws, no rules, or something else at the bottom.
            &[RULE, ">", RULE][..],
            &[">", FOOTER],
            &[RULE, ">", RULE, FOOTER, "me@host %"],
            &[RULE, "quoted", RULE, FOOTER],
            &["────────", ">", "────────", FOOTER],
            &[],
        ] {
            assert_eq!(read(other), None, "{other:?}");
        }
    }

    #[test]
    fn the_footer_names_the_mode_or_a_known_model() {
        for row in [
            "auto · Gemini 4 Carbon · medium",
            "plan · Gemini 4 Hydrogen",
            "esc to cancel     accept-edits · Claude Opus · high",
        ] {
            assert!(model_footer(row), "{row}");
        }
        // The client draws the model first and the mode a frame later.
        for row in [
            "Gemini 4 Hydrogen · low",
            "one · two",
            "medium",
            "auto ·  · medium",
            "",
        ] {
            assert!(!model_footer(row), "{row}");
        }
    }
}
