//! Codex screens, recognised by where their rows sit.
//!
//! Codex asks about a folder on a screen of its own. The heading is its first row, the key
//! row is its last, and the numbered choices sit directly above that. A conversation that
//! quotes the question has the client's banner above it and its editor below, so the quoted
//! rows are never the whole screen.
//!
//! Everything else is read from the bottom of the screen: the editor row, the status rows
//! under it, and the one block the client draws directly above it. History above that block
//! is conversation whatever it says.
//!
//! No rule here needs ink: every one is about which rows are where.

use crate::rows::{
    contains_ci, is_blank, is_decorative, is_dialog_hint, menu_option, starts_with_ci,
    strip_box_frame,
};

const HEADING: &str = "Folder access";
const KEYS: &str = "enter continue · esc back";
/// The choice that grants access. It is compared with a whole label, never searched for.
const ACCEPT_LABEL: &str = "Trust and continue";
/// The body opens with the question. Here it only ends the folder name above it: a small
/// terminal leaves no blank row between the two.
const QUESTION_PREFIX: &str = "Trust this folder?";
/// Below a repository's root the client notes which folder its answer is saved for.
const NOTE_PREFIX: &str = "Note: ";
const POINTER: &str = "› ";
const INDENT: &str = "  ";
/// The marks Codex draws before its editor's draft.
const PROMPTS: [char; 2] = ['›', '»'];

/// The folder question as Codex draws it.
pub(crate) struct FolderReading {
    /// The session's own folder, without whitespace. `None` when a short terminal drops it.
    pub own: Option<String>,
    /// The repository root the answer is saved for, when the session starts below it.
    pub root: Option<String>,
    pub selected: usize,
    pub accept: usize,
    pub choice_count: usize,
}

struct Choice<'a> {
    selected: bool,
    number: Option<u32>,
    label: &'a str,
}

/// `› 1. Label` under the pointer and `  2. Label` otherwise. The mark is in the first
/// column.
fn parse_choice(line: &str) -> Option<Choice<'_>> {
    let (selected, rest) = match line.strip_prefix(POINTER) {
        Some(rest) => (true, rest),
        None => (false, line.strip_prefix(INDENT)?),
    };
    let (digit, label) = rest.split_once(". ")?;
    let label = label.trim_end();
    if digit.len() != 1 || label.is_empty() || label.starts_with(' ') {
        return None;
    }
    Some(Choice {
        selected,
        number: digit.chars().next().and_then(|c| c.to_digit(10)),
        label,
    })
}

/// The folders named between the heading and the body: the session's own, and the
/// repository root the answer is saved for when the session starts below it. A long name
/// wraps over several rows. A short terminal shortens one and drops the other.
fn named_folders(rows: &[String]) -> (Option<String>, Option<String>) {
    enum At {
        Heading,
        Own,
        Note,
        Root,
        Body,
    }
    let (mut own, mut root) = (String::new(), String::new());
    let mut at = At::Heading;
    for row in rows {
        let text = row.trim();
        if text.starts_with(QUESTION_PREFIX) {
            break;
        }
        if text.starts_with(NOTE_PREFIX) {
            at = At::Note;
            continue;
        }
        let name = text.chars().filter(|c| !c.is_whitespace());
        at = match (at, text.is_empty(), text.starts_with('/')) {
            (At::Heading, true, _) => At::Heading,
            // The session's folder follows the heading at once.
            (At::Heading, false, true) | (At::Own, false, _) => {
                own.extend(name);
                At::Own
            }
            // The note runs on until the root's name.
            (At::Note, _, false) => At::Note,
            (At::Note, _, true) | (At::Root, false, _) => {
                root.extend(name);
                At::Root
            }
            _ => At::Body,
        };
    }
    let named = |name: String| (!name.is_empty()).then_some(name);
    (named(own), named(root))
}

/// The folder question, when it is the whole screen.
///
/// The heading must be the first row with anything on it and the key row the last, with
/// two to four choices numbered from one directly above the key row, exactly one pointer
/// and the client's exact accepting label.
pub(crate) fn folder_question(lines: &[String]) -> Option<FolderReading> {
    let first = lines.iter().position(|l| !is_blank(l))?;
    let last = lines.iter().rposition(|l| !is_blank(l))?;
    if lines[first].trim() != HEADING || lines[last].trim() != KEYS {
        return None;
    }
    let end = first + 1 + lines[first + 1..last].iter().rposition(|l| !is_blank(l))?;
    // One blank row at most separates the choices from the key row.
    if last - end > 2 {
        return None;
    }
    let mut start = end;
    while start > first + 1 && parse_choice(&lines[start - 1]).is_some() {
        start -= 1;
    }
    let choice_count = end + 1 - start;
    if !(2..=4).contains(&choice_count) {
        return None;
    }
    let (mut selected, mut accept) = (None, None);
    for (index, line) in lines[start..=end].iter().enumerate() {
        let choice = parse_choice(line)?;
        if choice.number.map(|n| n as usize) != Some(index + 1) {
            return None;
        }
        if choice.selected && selected.replace(index).is_some() {
            return None;
        }
        if choice.label == ACCEPT_LABEL && accept.replace(index).is_some() {
            return None;
        }
    }
    let (own, root) = named_folders(&lines[first + 1..start]);
    Some(FolderReading {
        own,
        root,
        selected: selected?,
        accept: accept?,
        choice_count,
    })
}

/// What the bottom of a Codex screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reading {
    /// The client refused the turn at its usage limit.
    UsageLimit,
    /// A turn is in progress.
    Working,
    /// An empty editor that takes a prompt.
    Idle,
    Unknown,
}

/// Rows searched upward from the screen's last row for the editor.
const EDITOR_REACH: usize = 31;
/// Rows the status block above the editor can take: its marker, its details, a tip and the
/// messages queued behind the turn.
const ACTIVITY_REACH: usize = 12;
/// Rows a wrapped usage-limit notice can take in a narrow terminal.
const NOTICE_ROWS: usize = 8;

const EFFORTS: [&str; 9] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "default",
];

/// `GPT-6.2-Astra high · ~/work`: the model and its effort, then whatever else the status
/// line is set to show. The client can draw model names in lower case and shows "default"
/// when no effort was chosen.
///
/// This crate keeps no table of model names, so any `gpt-` or `codex` model followed by an
/// effort is read as the footer. The row is only ever looked for under the editor.
fn model_footer(text: &str) -> bool {
    let Some((prefix, _)) = text.split_once('·') else {
        return false;
    };
    let Some((model, effort)) = prefix.trim().rsplit_once(char::is_whitespace) else {
        return false;
    };
    (starts_with_ci(model, "gpt-") || starts_with_ci(model, "codex"))
        && EFFORTS
            .iter()
            .any(|known| effort.eq_ignore_ascii_case(known))
}

/// `⚠ 2 warnings · f2 to view`: the warning counter, which can take a status row alone.
fn warning_footer(text: &str) -> bool {
    let Some((count, hint)) = text.strip_prefix("⚠ ").and_then(|t| t.split_once(' ')) else {
        return false;
    };
    !count.is_empty()
        && count.bytes().all(|b| b.is_ascii_digit())
        && matches!(hint, "warning · f2 to view" | "warnings · f2 to view")
}

/// A row the client draws under its editor that takes no answer.
fn status_footer(text: &str) -> bool {
    model_footer(text)
        || warning_footer(text)
        || text == "tab to queue message"
        || starts_with_ci(text, "← for agents")
        || starts_with_ci(text, "? for shortcuts")
        || contains_ci(text, "context left")
}

/// The editor at the bottom of a Codex screen.
struct Editor {
    row: usize,
    /// An empty prompt or the client's placeholder, with only status rows under it.
    empty: bool,
    /// The status rows under it include the model. The loading screen Codex paints before
    /// its folder question has the editor's shape and no model yet.
    model_footer: bool,
}

/// One of the client's placeholders for an empty editor.
///
/// A placeholder in other words reads as a draft: nothing but its dim ink, which the grid
/// does not keep, tells the two apart.
fn empty_prompt(prompt: &str) -> bool {
    let Some(rest) = prompt.strip_prefix(PROMPTS) else {
        return false;
    };
    let text = rest.trim();
    text.is_empty()
        || text.eq_ignore_ascii_case("ask codex to do anything")
        || text.eq_ignore_ascii_case("type a message or /command")
}

/// The editor: the lowest row that opens with the prompt mark in the first column, a draft's
/// further rows indented under it, then status rows and nothing else. A numbered or
/// yes-or-no row under the mark is a menu's choice, and no editor.
fn editor(lines: &[String]) -> Option<Editor> {
    let last = lines.iter().rposition(|l| !is_blank(l))?;
    let row = (last.saturating_sub(EDITOR_REACH)..=last)
        .rev()
        .find(|row| lines[*row].starts_with(PROMPTS))?;
    if menu_option(&lines[row]).is_some() {
        return None;
    }
    let (mut drafted, mut footer, mut model) = (false, false, false);
    for line in &lines[row + 1..=last] {
        if is_blank(line) || is_decorative(line) {
            continue;
        }
        let text = strip_box_frame(line);
        if status_footer(text) {
            footer = true;
            model |= model_footer(text);
        } else if footer || !line.starts_with(INDENT) {
            // Text after the status rows, or at the margin: something else is drawn here.
            return None;
        } else {
            drafted = true;
        }
    }
    Some(Editor {
        row,
        empty: !drafted && empty_prompt(&lines[row]),
        model_footer: model,
    })
}

/// `• Working (12s • esc to interrupt)`: the status row of a turn in progress, at the
/// margin.
fn working_marker(line: &str) -> bool {
    let status = line.split('│').next().unwrap_or_default().trim_end();
    status.starts_with(['•', '◦'])
        && (status.ends_with("esc to interrupt)") || status.contains("esc to interrupt) ·"))
}

/// Whether the block the client draws directly above its editor is a turn in progress. The
/// status row sits at the margin. Under it there are only its own indented rows (details, a
/// tip, queued messages) and the heading of a collapsed question. A finished turn, a later
/// message or a refusal under the marker makes it history.
fn working_above(lines: &[String], editor: usize) -> bool {
    lines[editor.saturating_sub(ACTIVITY_REACH)..editor]
        .iter()
        .rev()
        .find(|line| {
            !(is_blank(line)
                || is_decorative(line)
                || line.starts_with(' ')
                || line.trim_end() == "• Queued follow-up inputs")
        })
        .is_some_and(|line| working_marker(line))
}

/// How Codex words its refusal at a usage limit, without whitespace and with a straight
/// apostrophe.
const LIMIT_NOTICE: &str = "■You'vehityourusagelimit";

/// Whether the block directly above the editor is Codex's notice that the account hit its
/// usage limit: `■ You've hit your usage limit. …` from the first column, wrapped onto rows
/// that also start in the first column, with only blank rows and rules between it and the
/// editor.
///
/// That is the history fence. Codex appends to its history, so a newer message, a turn's
/// status or a finished turn's separator would sit between an old notice and the editor,
/// and a notice with any of them under it is conversation. Rows the client indents (quoted
/// output, a message's later rows, a background-terminal count) are never the notice and
/// never part of it.
fn limit_notice_above(lines: &[String], editor: usize) -> bool {
    let Some(bottom) = (0..editor)
        .rev()
        .find(|row| !(is_blank(&lines[*row]) || is_decorative(&lines[*row])))
    else {
        return false;
    };
    let mut top = bottom;
    while !lines[top].starts_with("■ ") {
        let line = &lines[top];
        if top == 0
            || bottom - top + 1 >= NOTICE_ROWS
            || is_blank(line)
            || line.starts_with(char::is_whitespace)
            || line.starts_with(['›', '»', '•', '◦', '└', '⚠', '■', '─', '❯'])
        {
            return false;
        }
        top -= 1;
    }
    // A narrow terminal can break the notice inside its opening words.
    let mut shown = lines[top..=bottom]
        .iter()
        .flat_map(|line| line.chars())
        .filter(|c| !c.is_whitespace())
        .map(|c| if c == '’' { '\'' } else { c });
    LIMIT_NOTICE.chars().all(|c| shown.next() == Some(c))
        && shown.next().is_none_or(|next| !next.is_alphanumeric())
}

/// Words a dialog's heading or choice uses. Codex can keep its editor on screen under a
/// modal, and numbered answers from the conversation can sit right above the editor, so a
/// numbered row holds the editor only next to wording like this.
const DIALOG_HEADINGS: [&str; 7] = [
    "usage limit reached",
    "approve command",
    "allow this action",
    "do you want to proceed",
    "trust this",
    "do you trust",
    "quick safety check",
];
const DIALOG_LABELS: [&str; 8] = [
    "usage credits",
    "extra usage",
    "upgrade plan",
    "pay-as-you-go",
    "stop and wait",
    "allow once",
    "trust this folder",
    "deny this",
];

/// Whether a dialog's choices or key hint sit directly above the editor. Such an editor is
/// not ready for a prompt: the keyboard may belong to the dialog.
fn dialog_above(lines: &[String], editor: usize) -> bool {
    // The rows within reach of the editor, nearest first, rules not counted.
    let near = || {
        lines[..editor]
            .iter()
            .rev()
            .filter(|line| !is_decorative(line))
            .take(6)
    };
    let heading = near().any(|line| DIALOG_HEADINGS.iter().any(|h| contains_ci(line, h)));
    near().take(3).any(|line| {
        is_dialog_hint(line)
            || ((heading || DIALOG_LABELS.iter().any(|label| contains_ci(line, label)))
                && menu_option(strip_box_frame(line)).is_some())
    })
}

const PICKER_FOOTER: &str = "enter select · esc back";
const CREDITS_BANNER: &str = concat!(
    "You've reached your workspace credit limit ",
    "Your workspace is out of credits. Ask your workspace owner to add more. Notify owner?"
);
const USAGE_BANNER: &str = concat!(
    "Usage limit reached ",
    "Request a limit increase from your owner to continue using codex. Request increase?"
);
const ADVICE_HEADING: &str = "Approaching rate limits";

/// Whether `lines`, read bottom up, spell `expected` word for word, whatever the wrapping.
fn matches_wrapped_body<'a>(lines: impl Iterator<Item = &'a str>, expected: &str) -> bool {
    let mut words = expected.split_whitespace().rev().peekable();
    for line in lines {
        for word in line.split_whitespace().rev() {
            if words.next() != Some(word) {
                return false;
            }
        }
        if words.peek().is_none() {
            return true;
        }
    }
    false
}

/// The picker Codex opens in place of its editor when a workspace member's request is
/// refused: the client's own banner, `1. Yes (y)` and `2. No (default) (n)` with one
/// pointer, and its key row as the last row on the screen.
fn workspace_limit_picker(lines: &[String]) -> bool {
    let mut bottom = lines.iter().rev().map(|line| line.trim());
    if bottom.by_ref().find(|line| !line.is_empty()) != Some(PICKER_FOOTER) {
        return false;
    }
    let Some(no) = bottom.by_ref().find(|line| !line.is_empty()) else {
        return false;
    };
    if !matches!(
        (bottom.next(), no),
        (Some("› 1. Yes (y)"), "2. No (default) (n)")
            | (Some("1. Yes (y)"), "› 2. No (default) (n)")
    ) {
        return false;
    }
    let body = bottom
        .skip_while(|line| line.is_empty())
        .take_while(|line| !line.is_empty())
        .take(8);
    matches_wrapped_body(body.clone(), CREDITS_BANNER) || matches_wrapped_body(body, USAGE_BANNER)
}

/// A choice's own label, alone or followed by its description in a column of its own.
fn labelled(row: &str, label: &str) -> bool {
    row.strip_prefix(label)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with("  "))
}

/// Codex can open its suggestion to switch to a cheaper model right under its notice that
/// the account hit its usage limit. The suggestion takes the editor's place. Says whether
/// the screen ends in exactly that suggestion, directly below that notice.
fn limit_advice(lines: &[String]) -> bool {
    fn skip_blank<'a>(rows: &mut std::iter::Peekable<impl Iterator<Item = &'a str>>) {
        while rows.next_if(|row| row.is_empty()).is_some() {}
    }
    // Rows keep their leading spaces: Codex draws the notice from the first column.
    let mut rows = lines.iter().rev().map(|line| line.trim_end()).peekable();
    skip_blank(&mut rows);
    if rows.next().map(str::trim_start) != Some(PICKER_FOOTER) {
        return false;
    }
    skip_blank(&mut rows);
    // The three choices, bottom up, with exactly one selected.
    let (Some(third), Some(second), Some(first)) = (rows.next(), rows.next(), rows.next()) else {
        return false;
    };
    let mut selected = 0;
    let [first, second, third] = [first, second, third].map(|row| {
        let row = row.trim_start();
        row.strip_prefix(POINTER).map_or(row, |label| {
            selected += 1;
            label
        })
    });
    skip_blank(&mut rows);
    let Some(model) = rows.next().and_then(|question| {
        question
            .trim_start()
            .strip_prefix("Switch to ")?
            .strip_suffix(" for lower credit usage?")
    }) else {
        return false;
    };
    if selected != 1
        || model.is_empty()
        || model.contains(char::is_whitespace)
        || !first
            .strip_prefix("1. Switch to ")
            .is_some_and(|rest| labelled(rest, model))
        || !labelled(second, "2. Keep current model")
        || !labelled(third, "3. Keep current model (never show again)")
        || rows.next().map(str::trim_start) != Some(ADVICE_HEADING)
    {
        return false;
    }
    skip_blank(&mut rows);
    // The notice can wrap. Codex draws it and its wrapped rows from the first column, and
    // nothing else may stand between it and the heading.
    for row in rows.take(4) {
        if row.is_empty() || row.starts_with(char::is_whitespace) {
            return false;
        }
        if let Some(notice) = row.strip_prefix("■ ") {
            return notice.starts_with("You’ve hit your usage limit")
                || notice.starts_with("You've hit your usage limit");
        }
        if row.starts_with(['›', '»', '•', '└', '⚠', '■']) {
            return false;
        }
    }
    false
}

/// Reads the bottom of a Codex screen.
///
/// A usage-limit refusal is one of three layouts, each the client's own: the notice
/// directly above an empty editor, the model suggestion directly under the notice, or the
/// workspace picker with its banner. A turn in progress is the status row directly above
/// the editor. An idle editor is empty, shows the model under it, has no turn in progress
/// and no dialog's rows next to it. Anything else, a draft included, is unknown.
pub(crate) fn read(lines: &[String]) -> Reading {
    // The folder question is a screen of its own. `CodexState` has no state for it.
    if folder_question(lines).is_some() {
        return Reading::Unknown;
    }
    if workspace_limit_picker(lines) || limit_advice(lines) {
        return Reading::UsageLimit;
    }
    let Some(editor) = editor(lines) else {
        return Reading::Unknown;
    };
    if working_above(lines, editor.row) {
        return Reading::Working;
    }
    if !editor.empty {
        // A move at a limit would discard what was typed.
        return Reading::Unknown;
    }
    if limit_notice_above(lines, editor.row) {
        return Reading::UsageLimit;
    }
    if editor.model_footer && !dialog_above(lines, editor.row) {
        Reading::Idle
    } else {
        Reading::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BACK: &str = "  2. Back to Agent Command Center";
    const NOTE: [&str; 2] = [
        "  Note: This folder is inside a Git project. The answer is saved for the",
        "  repository root:",
    ];

    fn screen(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| (*row).to_string()).collect()
    }

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    fn accept_row(prefix: &str) -> String {
        format!("{prefix}{ACCEPT_LABEL}")
    }

    /// The roomy layout: blank rows around the names, the body and the choices.
    fn question(named: &[&str], choices: &[&str]) -> Vec<String> {
        let heading = format!("  {HEADING}");
        let body = format!("  {QUESTION_PREFIX} Codex can read, edit, and run files here.");
        let keys = format!("  {KEYS}");
        let mut rows = vec!["", heading.as_str()];
        rows.extend_from_slice(named);
        rows.extend_from_slice(&[
            "",
            body.as_str(),
            "  Continue only if these files are yours.",
            "",
        ]);
        rows.extend_from_slice(choices);
        rows.extend_from_slice(&["", keys.as_str(), "", ""]);
        screen(&rows)
    }

    /// A terminal with few rows: no blank row anywhere.
    fn compact(named: &[&str], choices: &[&str]) -> Vec<String> {
        question(named, choices)
            .into_iter()
            .filter(|row| !row.is_empty())
            .collect()
    }

    /// (own, root, selected, accept, choice count)
    type Read = (Option<String>, Option<String>, usize, usize, usize);

    fn folder(rows: &[String]) -> Option<Read> {
        folder_question(rows).map(|q| (q.own, q.root, q.selected, q.accept, q.choice_count))
    }

    #[test]
    fn the_question_is_read_from_a_screen_of_its_own() {
        let accept = accept_row("› 1. ");
        let found = folder(&question(&["  /work/app"], &[&accept, BACK])).unwrap();
        assert_eq!(found, (Some("/work/app".into()), None, 0, 0, 2));

        let moved = folder(&question(
            &["  /work/app"],
            &[&accept_row("  1. "), "› 2. Back to Agent Command Center"],
        ))
        .unwrap();
        assert_eq!((moved.2, moved.3), (1, 0));

        let small = folder(&compact(&["  /work/app"], &[&accept, BACK])).unwrap();
        assert_eq!(small, found);
    }

    #[test]
    fn the_repository_a_folder_belongs_to_is_named_beside_it() {
        let accept = accept_row("› 1. ");
        let named = ["  /work/app/pkg", "", NOTE[0], NOTE[1], "  /work/app"];
        for rows in [
            question(&named, &[&accept, BACK]),
            compact(&named, &[&accept, BACK]),
        ] {
            let found = folder(&rows).unwrap();
            assert_eq!(found.0.as_deref(), Some("/work/app/pkg"));
            assert_eq!(found.1.as_deref(), Some("/work/app"));
        }

        // Long names wrap wherever the row ends, inside a word or on a space. A name is
        // read without its whitespace.
        let wrapped = [
            "  /work/a long na",
            "  me/app/pk",
            "  g",
            NOTE[0],
            NOTE[1],
            "  /work/a long",
            "  name/app",
        ];
        for rows in [
            question(&wrapped, &[&accept, BACK]),
            compact(&wrapped, &[&accept, BACK]),
        ] {
            let found = folder(&rows).unwrap();
            assert_eq!(found.0.as_deref(), Some("/work/alongname/app/pkg"));
            assert_eq!(found.1.as_deref(), Some("/work/alongname/app"));
        }
    }

    #[test]
    fn a_short_terminal_shortens_one_name_and_drops_the_other() {
        let accept = accept_row("› 1. ");
        let named = [NOTE[0], NOTE[1], "  /Volumes/work/…/checkouts/app"];
        let found = folder(&compact(&named, &[&accept, BACK])).unwrap();
        assert_eq!(found.0, None);
        assert_eq!(found.1.as_deref(), Some("/Volumes/work/…/checkouts/app"));

        // Nothing is named at all: the choices are read, and nothing claims to know the
        // folder.
        let bare = folder(&compact(&[], &[&accept, BACK])).unwrap();
        assert_eq!((bare.0, bare.1), (None, None));
        // Text this crate does not know under the heading names no folder either.
        let other = folder(&question(
            &["  Shared folder", "  /work/app"],
            &[&accept, BACK],
        ))
        .unwrap();
        assert_eq!((other.0, other.1), (None, None));
    }

    #[test]
    fn rows_that_only_resemble_the_choices_are_not_a_question() {
        let accept = accept_row("› 1. ");
        let plain = accept_row("  1. ");
        for choices in [
            // No pointer, and two of them.
            vec![plain.as_str(), BACK],
            vec![accept.as_str(), "› 2. Back to Agent Command Center"],
            // One choice, and five.
            vec![accept.as_str()],
            vec![accept.as_str(), BACK, "  3. More", "  4. More", "  5. More"],
            // Numbers that do not count up from one.
            vec![BACK, accept.as_str()],
            vec![accept.as_str(), "  3. Back to Agent Command Center"],
            // A mark that is not in the first column, or not set off from the number.
            vec![accept_row(" › 1. ").as_str(), BACK],
            vec![accept_row("›1. ").as_str(), BACK],
            vec![accept_row("› 1.  ").as_str(), BACK],
            // Another accepting label, none, and two.
            vec![format!("{accept} for every folder").as_str(), BACK],
            vec!["› 1. Continue", BACK],
            vec![accept.as_str(), "  2. Back", &accept_row("  3. ")],
            // A gap inside the choices.
            vec![accept.as_str(), "", BACK],
        ] {
            let rows = question(&["  /work/app"], &choices);
            assert_eq!(folder(&rows), None, "{choices:?}");
        }
        assert_eq!(folder(&[]), None);
        assert_eq!(folder(&screen(&["", ""])), None);
        assert_eq!(folder(&screen(&["  Folder access"])), None);
    }

    #[test]
    fn the_question_has_to_be_the_whole_screen() {
        let accept = accept_row("› 1. ");
        let live = question(&["  /work/app"], &[&accept, BACK]);
        assert!(folder(&live).is_some());
        // `CodexState` has no state for the question, and it is never an idle editor.
        assert_eq!(read(&live), Reading::Unknown);

        // Quoted in a conversation: the editor and its footer are below.
        let mut quoted = live.clone();
        quoted.truncate(quoted.len() - 2);
        quoted.extend(screen(&[
            "",
            "› Ask Codex to do anything",
            "",
            "  gpt-5 default · /work/app",
        ]));
        assert_eq!(folder(&quoted), None);

        // Printed by a shell: its prompt is below.
        let mut printed = live.clone();
        printed.truncate(printed.len() - 2);
        printed.push("me@host app %".into());
        assert_eq!(folder(&printed), None);

        // Anything above the heading is another screen.
        let mut under_banner = screen(&[">_ OpenAI Codex (v0.169.0)", ""]);
        under_banner.extend(live.clone());
        assert_eq!(folder(&under_banner), None);

        // The key row ends it. Without that row the choices are not being asked.
        let keys = live.iter().rposition(|row| !row.is_empty()).unwrap();
        let mut unfinished = live.clone();
        unfinished.truncate(keys);
        assert_eq!(folder(&unfinished), None);
        let mut reworded = live.clone();
        reworded[keys] = "  enter continue".into();
        assert_eq!(folder(&reworded), None);
        let mut distant = live.clone();
        distant.splice(keys..keys, screen(&["", ""]));
        assert_eq!(folder(&distant), None);

        let mut renamed = live;
        renamed[1] = "  Folder settings".into();
        assert_eq!(folder(&renamed), None);
    }

    /// The editor as Codex 0.174 draws it, between two rules.
    const RULED: &str = "────────────────────────────────────────\n› Ask Codex to do anything\n────────────────────────────────────────\n  GPT-6.2-Astra high · ~/work\n  ← for agents · ? for shortcuts            ⚠ 1 warning · f2 to view";
    /// The editor as Codex 0.169 draws it.
    const PLAIN: &str = "» Ask Codex to do anything\n\n  GPT-6.2-Astra ultra · ~ · Main [default]\n  ← for agents · ? for shortcuts";
    const NOTICE: &str = "■ You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Dec\n5th, 2026 3:13 PM.";

    fn above(rows: &str, editor: &str) -> Reading {
        read(&lines(&format!("{rows}\n\n{editor}")))
    }

    #[test]
    fn an_empty_editor_with_its_model_under_it_is_idle() {
        for editor in [RULED, PLAIN] {
            assert_eq!(read(&lines(editor)), Reading::Idle, "{editor}");
            assert_eq!(
                above("• All checks pass.\n\n─ Worked for 1m 02s ─────", editor),
                Reading::Idle
            );
            // A bare prompt mark is an empty editor too.
            let bare = editor.replace(" Ask Codex to do anything", "");
            assert_eq!(read(&lines(&bare)), Reading::Idle, "{bare}");
            // An answer that ends in a numbered list is conversation.
            assert_eq!(
                above(
                    "• Next steps:\n  1. Run the tests\n  2. Open the PR",
                    editor
                ),
                Reading::Idle
            );
        }
        // The loading screen Codex paints before its folder question shows no model yet.
        let loading = "  >_ OpenAI Codex (v0.174.0)\n     loading\n\n────────────\n› Ask Codex to do anything\n────────────\n  ? for shortcuts";
        assert_eq!(read(&lines(loading)), Reading::Unknown);
        // A draft, on one row or several, is neither idle nor working.
        for draft in [
            "› fix the build\n\n  GPT-6.2-Astra high · ~",
            "› first line\n  second line\n\n  GPT-6.2-Astra high · ~",
            "› Explain this codebase\n\n  GPT-6.2-Astra high · ~",
        ] {
            assert_eq!(read(&lines(draft)), Reading::Unknown, "{draft}");
        }
        // Something else drawn under the editor.
        for under in [
            "› Ask Codex to do anything\n\n  GPT-6.2-Astra high · ~\nme@host %",
            "› Ask Codex to do anything\nNew activity · enter/esc latest · ? shortcuts",
            "› 1. Yes\n  2. No\n\n  GPT-6.2-Astra high · ~",
        ] {
            assert_eq!(read(&lines(under)), Reading::Unknown, "{under}");
        }
        assert_eq!(read(&[]), Reading::Unknown);
        assert_eq!(read(&lines("$ ls\na b c\n$")), Reading::Unknown);
    }

    #[test]
    fn a_turn_in_progress_is_the_status_row_directly_above_the_editor() {
        for editor in [RULED, PLAIN] {
            for status in [
                "• Working (12s • esc to interrupt)",
                "◦ Working (2s • esc to interrupt)",
                "• Compacting context (54s • esc to interrupt)",
                "• Working (3m • esc to interrupt)\n  └ Tip: Use /mcp to list configured MCP tools.",
                "• Working (1h 38m 22s • esc to interrupt)\n• Queued follow-up inputs\n  ? 1 question\n    ⇧← to answer",
                "• Working (9s • esc to interrupt) · 1 background terminal running",
            ] {
                assert_eq!(above(status, editor), Reading::Working, "{status}");
            }
            // A draft typed during the turn does not hide it.
            let drafting = editor.replace("Ask Codex to do anything", "and then run the tests");
            assert_eq!(
                above("• Working (12s • esc to interrupt)", &drafting),
                Reading::Working
            );
            for history in [
                // The turn finished, or a later row closed it.
                "• Working (12s • esc to interrupt)\n─ Worked for 3m ─",
                "• Working (12s • esc to interrupt)\n■ Conversation interrupted",
                "• Working (12s • esc to interrupt)\n› and another thing",
                // Quoted inside a message or a draft, it is indented.
                "• The status row read:\n  • Working (9s • esc to interrupt)",
                "• Worked (12s)",
                "• Working on it",
            ] {
                assert_ne!(above(history, editor), Reading::Working, "{history}");
            }
        }
        assert_eq!(
            read(&lines(
                "› draft\n  • Working (9s • esc to interrupt)\n\n  GPT-6.2-Astra high · ~"
            )),
            Reading::Unknown
        );
    }

    #[test]
    fn the_usage_limit_notice_counts_only_directly_above_an_empty_editor() {
        for editor in [RULED, PLAIN] {
            for notice in [
                NOTICE,
                "■ You've hit your usage limit. Try again at 3:13 PM.",
                "■ You’ve hit your usage limit.",
                // A narrow terminal breaks the notice anywhere.
                "■ You've hit your usage\nlimit. Visit https://chatgpt.com/settings/usage\nto purchase more credits.",
                "■ You’ve hit y\nour usage limi\nt.",
            ] {
                assert_eq!(above(notice, editor), Reading::UsageLimit, "{notice}");
                // Older history above the notice changes nothing.
                assert_eq!(
                    above(
                        &format!("› go on\n\n• Working (3s • esc to interrupt)\n\n{notice}"),
                        editor
                    ),
                    Reading::UsageLimit
                );
            }
            // The history fence: anything the client drew after the notice makes it
            // conversation.
            for after in [
                "› try again",
                "• Working (2s • esc to interrupt)",
                "─ Worked for 3m ─",
                "• Done. The limit message above is old.",
                "  2 background terminals running · /ps to view · /stop to close",
                "⚠ Heads up, you have less than 5% of your weekly limit left.",
            ] {
                let rows = format!("{NOTICE}\n\n{after}");
                assert_ne!(above(&rows, editor), Reading::UsageLimit, "{after}");
            }
            // The same words anywhere else are conversation.
            for quoted in [
                "› Print ‘■ You’ve hit your usage limit’ in a fixture",
                "• The CLI printed: ■ You've hit your usage limit.",
                "• It printed:\n  ■ You've hit your usage limit. Try again later.",
                "■ You've hit your build timeout.",
                "■ You've hit your usage limits before, so plan ahead.",
                "You've hit your usage limit.",
                "■ Conversation interrupted - tell the model what to do differently.",
            ] {
                assert_ne!(above(quoted, editor), Reading::UsageLimit, "{quoted}");
            }
            // A draft keeps the screen unknown: a move would discard it.
            let drafting = editor.replace("Ask Codex to do anything", "one more thing");
            assert_eq!(above(NOTICE, &drafting), Reading::Unknown);
        }
        // Without the editor nothing says the notice is the last thing drawn.
        assert_eq!(read(&lines(NOTICE)), Reading::Unknown);
    }

    #[test]
    fn a_dialog_next_to_the_editor_keeps_it_from_reading_as_idle() {
        for rows in [
            "Approve command?\n› 1. Yes\n  2. No",
            "  Allow this action?\n  1. Allow once\n  2. Deny this",
            "Do you want to proceed? [y/n]",
            "  Press enter to continue",
            "  Enter to confirm · Esc to cancel",
        ] {
            assert_eq!(
                read(&lines(&format!("{rows}\n{PLAIN}"))),
                Reading::Unknown,
                "{rows}"
            );
        }
    }

    #[test]
    fn the_workspace_picker_and_the_model_suggestion_are_limit_screens() {
        const CREDITS: &str = "  You've reached your workspace credit limit\n  Your workspace is out of credits. Ask your workspace owner to add more. Notify owner?\n\n\n  1. Yes (y)\n› 2. No (default) (n)\n\n  enter select · esc back";
        assert_eq!(read(&lines(CREDITS)), Reading::UsageLimit);
        let usage = "  Usage limit reached\n  Request a limit increase from your owner to continue\n  using codex. Request increase?\n\n› 1. Yes (y)\n  2. No (default) (n)\n\n  enter select · esc back";
        assert_eq!(read(&lines(usage)), Reading::UsageLimit);
        for changed in [
            CREDITS.replace("› 2. No", "  2. No"),
            CREDITS.replace("  1. Yes", "› 1. Yes"),
            CREDITS.replace("out of credits", "low on credits"),
            CREDITS.replace("enter select · esc back", "enter select"),
            format!("{CREDITS}\n\n{PLAIN}"),
        ] {
            assert_ne!(read(&lines(&changed)), Reading::UsageLimit, "{changed}");
        }

        const ADVICE: &str = "■ You’ve hit your usage limit. Try again at 3:13 PM.\n\n  Approaching rate limits\n  Switch to gpt-6.2-mini for lower credit usage?\n\n› 1. Switch to gpt-6.2-mini\n  2. Keep current model\n  3. Keep current model (never show again)\n\n  enter select · esc back";
        assert_eq!(read(&lines(ADVICE)), Reading::UsageLimit);
        for changed in [
            ADVICE.replace(
                "■ You’ve hit your usage limit.",
                "■ Something else happened.",
            ),
            ADVICE.replace("■ You’ve hit", "  ■ You’ve hit"),
            ADVICE.replace("› 1. Switch", "  1. Switch"),
            ADVICE.replace("  2. Keep", "› 2. Keep"),
            ADVICE.replace("1. Switch to gpt-6.2-mini", "1. Switch to gpt-6.2-max"),
            ADVICE.replace("Approaching rate limits", "Rate limits"),
            ADVICE.replace("3:13 PM.\n", "3:13 PM.\n\n› ok\n"),
        ] {
            assert_ne!(read(&lines(&changed)), Reading::UsageLimit, "{changed}");
        }
    }

    #[test]
    fn status_rows_are_the_clients_own() {
        for row in [
            "GPT-6.2-Astra high · ~/work",
            "gpt-6.2-astra default · ~ · Main [default]",
            "GPT-6.1 Terra xhigh · /tmp",
        ] {
            assert!(model_footer(row), "{row}");
        }
        for row in [
            "GPT-6.2-Astra · ~/work",
            "GPT-6.2-Astra high",
            "Gemini 4 high · ~",
            "a draft about gpt-6 · high",
        ] {
            assert!(!model_footer(row), "{row}");
        }
        assert!(warning_footer("⚠ 1 warning · f2 to view"));
        assert!(warning_footer("⚠ 12 warnings · f2 to view"));
        assert!(!warning_footer("⚠ weekly limit: 0% left"));
    }
}
