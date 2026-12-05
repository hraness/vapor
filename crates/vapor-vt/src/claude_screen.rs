//! Claude Code screens, recognised by where their rows sit.
//!
//! A terminal can show any sentence: an agent quotes a dialog, a transcript scrolls past, a
//! person pastes one into a draft. Nothing here asks whether a phrase is visible. A live
//! folder question is the last block on the screen, and a live composer sits between two
//! rules above the client's status rows. Text that is merely displayed has neither shape.
//!
//! [`crate::VtScreen`] keeps characters only: no ink (bold, dim) and no cursor shape. A
//! reader that had them could check a little more. Each place where such a check is
//! missing says so, and why the reading is still safe.

use crate::rows::{
    contains_ci, indent, is_blank, is_decorative, is_dialog_hint, menu_option, reach,
    strip_box_frame, text_width,
};

/// The client's own accepting choice. An accepting choice on the screen's last row is read
/// only with this label, because that row may not be drawn to its end yet.
const ACCEPT_LABEL: &str = "Yes, I trust this folder";
/// The client's question under the folder. A compact layout sets it right below the folder.
const QUESTION_PREFIX: &str = "Quick safety check:";
/// Pointers a menu of the client's can show beside its selected choice.
const POINTERS: [char; 3] = ['❯', '›', '>'];
/// The folder question's own pointer.
const FOLDER_POINTER: char = '❯';
/// Rows searched above the choices for the dialog's rule. The body can list several
/// warnings.
const RULE_REACH: usize = 40;
/// A long folder name wraps. More rows than this is not a folder name.
const FOLDER_ROWS: usize = 8;
/// What the declining choice may say after "no".
const DECLINES: [&[&str]; 7] = [
    &[],
    &["exit"],
    &["quit"],
    &["exit", "claude"],
    &["exit", "claude", "code"],
    &["quit", "claude"],
    &["quit", "claude", "code"],
];
/// What the accepting choice grants, after "yes" and an optional "i".
const GRANTS: [&str; 3] = ["trust", "proceed", "continue"];
/// What the accepting choice may name after its grant: the folder the question shows, and
/// nothing past it.
const GRANTED: [&[&str]; 10] = [
    &[],
    &["this", "folder"],
    &["the", "folder"],
    &["this", "directory"],
    &["the", "directory"],
    &["this", "workspace"],
    &["the", "workspace"],
    &["this", "project"],
    &["the", "project"],
    &["it"],
];
/// The keys a row under the choices may name.
const KEYS: [&str; 5] = ["enter", "esc", "escape", "return", "tab"];
const ARROWS: [char; 4] = ['↑', '↓', '←', '→'];
/// Rows the client can draw below the composer: a status line, the mode, running agents.
const STATUS_ROWS: usize = 24;
const DRAFT_ROWS: usize = 40;
/// A task list can sit between the progress row and the composer.
const ACTIVITY_ROWS: usize = 16;

/// The folder question as Claude Code draws it.
pub(crate) struct FolderReading {
    pub folder: String,
    pub selected: usize,
    pub accept: usize,
}

/// The rule the client draws across the terminal over a dialog: dashes only, from the first
/// column.
fn is_frame_rule(line: &str) -> bool {
    line.chars().count() >= 8 && line.chars().all(|c| c == '─')
}

/// Whether `next`, a trimmed row, can carry on the paragraph that `row` ends in a terminal
/// `columns` wide. The client pads its text by a column on each side and wraps a paragraph
/// only where its next word does not fit, so a row with room left for that word ended its
/// paragraph.
fn wraps_onto(row: &str, next: &str, columns: usize) -> bool {
    let word = next.split(' ').next().unwrap_or_default();
    text_width(row.trim()) + 1 + text_width(word) > columns.saturating_sub(2 * indent(row))
}

/// A row drawn as a rule, from any column and with any text set into it.
fn drawn_as_rule(row: &str) -> bool {
    let dashes = row.chars().filter(|c| *c == '─').count();
    dashes >= 8 && dashes * 2 >= row.chars().filter(|c| !c.is_whitespace()).count()
}

/// One of the folder question's two choices.
struct FolderChoice<'a> {
    selected: bool,
    /// Where the choice's number, or its label when it has none, starts.
    column: usize,
    number: Option<usize>,
    label: &'a str,
}

/// A row read as a choice: spaces, the pointer and one space when the choice is selected,
/// "1. " or "2. " when the choices are numbered, then the label.
fn folder_choice(row: &str) -> Option<FolderChoice<'_>> {
    let mut body = row.trim_start_matches(' ');
    let mut column = row.len() - body.len();
    let mut selected = false;
    if let Some(rest) = body.strip_prefix(FOLDER_POINTER) {
        body = rest.strip_prefix(' ')?;
        selected = true;
        column += 2;
    }
    let (number, label) = match body.split_at_checked(3) {
        Some(("1. ", label)) => (Some(1), label),
        Some(("2. ", label)) => (Some(2), label),
        _ => (None, body),
    };
    (!label.is_empty() && !label.starts_with(' ')).then_some(FolderChoice {
        selected,
        column,
        number,
        label,
    })
}

/// A choice's words in lower case, with the punctuation of a sentence left out. `None` when
/// the choice has any other character: a digit, a symbol, or a letter outside ASCII, which
/// includes every letter that only looks like an ASCII one.
fn choice_words(label: &str) -> Option<Vec<String>> {
    let allowed = |c: char| c.is_ascii_alphabetic() || matches!(c, ' ' | ',' | '.' | '\'' | '’');
    label.chars().all(allowed).then(|| {
        label
            .split(' ')
            .map(|word| {
                word.chars()
                    .filter(char::is_ascii_alphabetic)
                    .collect::<String>()
                    .to_ascii_lowercase()
            })
            .filter(|word| !word.is_empty())
            .collect()
    })
}

/// The declining choice: "no", and at most an exit from the client.
fn declines(words: &[String]) -> bool {
    words.split_first().is_some_and(|(no, rest)| {
        no == "no"
            && DECLINES
                .iter()
                .any(|after| rest.iter().map(String::as_str).eq(after.iter().copied()))
    })
}

/// The accepting choice: "yes", an optional "i", a grant, and at most the folder it is for.
fn accepts(words: &[String]) -> bool {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let Some((yes, rest)) = words.split_first() else {
        return false;
    };
    let rest = rest.strip_prefix(&["i"][..]).unwrap_or(rest);
    *yes == "yes"
        && rest
            .split_first()
            .is_some_and(|(grant, named)| GRANTS.contains(grant) && GRANTED.contains(&named))
}

/// Whether a row under the choices names a key that answers them.
fn names_a_key(row: &str) -> bool {
    row.contains(ARROWS)
        || row
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| KEYS.iter().any(|key| word.eq_ignore_ascii_case(key)))
}

/// Whether a row has a word that starts with "trust", in any case.
fn says_trust(row: &str) -> bool {
    row.split(|c: char| !c.is_alphanumeric()).any(|word| {
        word.get(..5)
            .is_some_and(|start| start.eq_ignore_ascii_case("trust"))
    })
}

/// The folder question, when it is what the terminal is waiting on. `columns` is the
/// terminal's width, when it is known.
///
/// The reader is strict about what is granted and tolerant about how the question is
/// introduced. The dialog is the last thing on the screen: a rule, a title in any words, the
/// folder, a body that asks about trust, two choices next to each other, and at most one
/// row that names a key. Between the rule and the choices there is no other rule and no
/// other pointer. One choice declines and the other trusts or proceeds, each in a few
/// allowed words, and the accepting one names nothing past the folder the question shows.
/// A choice or a hint that reaches the terminal's last column may have been cut off, and
/// the screen is not read.
///
/// No ink is read here or in the reader this is ported from: the question is recognised by
/// its rows alone.
pub(crate) fn folder_question(lines: &[String], columns: Option<usize>) -> Option<FolderReading> {
    // Most screens have no pointer on a choice. Those are left before anything is allocated.
    let lowest = lines
        .iter()
        .rposition(|line| line.contains(FOLDER_POINTER))?;
    folder_choice(lines[lowest].trim_end()).filter(|choice| choice.selected)?;
    let rows: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
    let blank = |row: usize| rows[row].trim().is_empty();
    let last = (0..rows.len()).rev().find(|row| !blank(*row))?;
    // The lowest pointer on the screen is on one of the two choices.
    let pointer = (0..=last)
        .rev()
        .find(|row| rows[*row].contains(FOLDER_POINTER))?;
    let chosen = folder_choice(rows[pointer]).filter(|choice| choice.selected)?;
    let column = chosen.column;
    let choice_at = |row: usize| {
        rows.get(row)
            .and_then(|text| folder_choice(text))
            .filter(|choice| choice.column == column)
    };
    let (first, choices) = match (
        pointer.checked_sub(1).and_then(&choice_at),
        choice_at(pointer + 1),
    ) {
        (Some(above), None) => (pointer - 1, [above, chosen]),
        (None, Some(below)) => (pointer, [chosen, below]),
        // One choice, or two beside the pointer.
        _ => return None,
    };
    let second = first + 1;
    if choices.iter().all(|choice| choice.selected)
        || first.checked_sub(1).and_then(&choice_at).is_some()
        || choice_at(second + 1).is_some()
    {
        return None;
    }
    let mut below = (second + 1..=last).filter(|row| !blank(*row));
    let hint = match (below.next(), below.next()) {
        (None, _) => None,
        (Some(hint), None) if names_a_key(rows[hint]) => Some(hint),
        _ => return None,
    };
    if let Some(columns) = columns
        && [first, second]
            .into_iter()
            .chain(hint)
            .any(|row| reach(rows[row]) >= columns)
    {
        return None;
    }
    // The dialog's own rule, with no other rule and no other pointer between it and the
    // choices.
    let rule = (first.saturating_sub(RULE_REACH)..first)
        .rev()
        .find(|row| drawn_as_rule(rows[*row]) || rows[*row].contains(FOLDER_POINTER))
        .filter(|row| is_frame_rule(rows[*row]))?;
    let names_a_folder = |row: usize| rows[row].trim_start().starts_with(['/', '~']);
    let title = rule + 1;
    if title >= first || blank(title) || names_a_folder(title) {
        return None;
    }
    // A title that wraps stays title. The folder is the first row after it that starts
    // with a folder name.
    let after_title = (title..first)
        .find(|row| blank(*row) || names_a_folder(*row))
        .unwrap_or(first);
    let start = (after_title..first).find(|row| names_a_folder(*row))?;
    // A compact layout sets the folder right under the title and the question right under
    // the folder. There a row with room left for the next row's first word ended the name.
    let compact = (start == after_title).then(|| text_width(rows[rule]));
    let padding = indent(rows[start]);
    let right_margin = columns
        .unwrap_or_else(|| text_width(rows[rule]))
        .saturating_sub(padding);
    let mut end = start;
    let mut folder = String::new();
    while end < first.min(start + FOLDER_ROWS) {
        let text = rows[end].trim();
        if text.is_empty()
            || text.starts_with(QUESTION_PREFIX)
            || (end > start && compact.is_some_and(|width| !wraps_onto(rows[end - 1], text, width)))
        {
            break;
        }
        // Only the screen's indentation is padding. A space within a path names a
        // different folder.
        if indent(rows[end]) < padding {
            return None;
        }
        // A row short of the wrapping column ended at a word boundary.
        if end > start && text_width(rows[end - 1]) < right_margin {
            folder.push(' ');
        }
        // `padding` leading bytes of this row are spaces, so the cut is on a boundary.
        folder.push_str(&lines[end].trim_end_matches(' ')[padding..]);
        end += 1;
    }
    if end == start
        || columns.is_some_and(|width| reach(lines[end - 1].trim_end_matches(' ')) >= width)
        || (end == start + FOLDER_ROWS
            && end < first
            && !blank(end)
            && !rows[end].trim_start().starts_with(QUESTION_PREFIX))
    {
        return None;
    }
    // Only Codex shortens a folder name with an ellipsis.
    if folder.contains('…')
        || !(title..first)
            .filter(|row| !(start..end).contains(row))
            .any(|row| says_trust(rows[row]))
    {
        return None;
    }
    let [one, two] = &choices;
    let words = [choice_words(one.label)?, choice_words(two.label)?];
    let accept = if declines(&words[0]) && accepts(&words[1]) {
        1
    } else if accepts(&words[0]) && declines(&words[1]) {
        0
    } else {
        return None;
    };
    // With nothing drawn under it, the last row may not be drawn to its end yet.
    if hint.is_none() && accept == 1 && two.label != ACCEPT_LABEL {
        return None;
    }
    // Older clients number both choices, in the order they are drawn. The numbers are only
    // checked: the caller is never handed a digit to type.
    if !matches!((one.number, two.number), (Some(1), Some(2)) | (None, None)) {
        return None;
    }
    Some(FolderReading {
        folder,
        selected: usize::from(two.selected),
        accept,
    })
}

/// The client's input box, when it is the last interactive thing on the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Composer {
    /// No draft: an empty prompt row.
    pub empty: bool,
    /// The draft is, word for word, one of the client's own placeholders for an empty
    /// editor: the row and column of its first letter. The client keeps its insertion
    /// point there. After the same words typed by a person, the insertion point is at
    /// their end.
    pub placeholder: Option<(usize, usize)>,
    /// The client shows a turn in progress.
    pub working: bool,
    /// The client's usage-limit notice is on the first row under the composer.
    pub limit_notice: bool,
}

fn is_rule(line: &str) -> bool {
    let line = line.trim_end();
    let dashes = line.chars().filter(|c| *c == '─').count();
    // A session name can be set into the rule.
    line.starts_with("────")
        && dashes >= 8
        && dashes * 2 >= line.chars().filter(|c| !c.is_whitespace()).count()
}

fn is_pointer_row(line: &str) -> bool {
    line.trim_start()
        .strip_prefix(POINTERS)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
}

/// `· Generating… (42s · ↓ 1.2k tokens)`: a spinner glyph, the activity, an ellipsis.
fn is_progress_row(line: &str) -> bool {
    let mut chars = line.chars();
    let Some(glyph) = chars.next() else {
        return false;
    };
    if glyph.is_alphanumeric() || glyph.is_whitespace() || ['⏺', '⎿', '│', '─'].contains(&glyph)
    {
        return false;
    }
    let Some((activity, after)) = chars
        .as_str()
        .strip_prefix(' ')
        .and_then(|rest| rest.split_once('…'))
    else {
        return false;
    };
    !activity.is_empty()
        && !activity.starts_with(' ')
        && activity.chars().count() <= 80
        && (after.trim().is_empty() || after.starts_with(" ("))
}

/// The words that open the notice Claude Code draws under its composer when a usage limit
/// stops the session. They are the client's own: the provider's settings change only the
/// waiting row under them.
const LIMIT_NOTICE: &str = "Usage limit reached";

/// Rows under the notice that belong to it: its waiting row, which can wrap once.
const LIMIT_NOTICE_ROWS: usize = 2;

/// Claude Code's notice that a usage limit stopped this session, as the client draws it on
/// the first row under its composer: a warning sign, its own words and the reset time when
/// it knows it. A notice that says more, a wrap-up that is still running or work continuing
/// at lower priority, does not stop the session.
fn limit_notice(row: &str) -> bool {
    let row = row.trim();
    let row = row.strip_prefix('⚠').map_or(row, str::trim_start);
    row.strip_prefix(LIMIT_NOTICE).is_some_and(|rest| {
        rest.is_empty()
            || rest
                .strip_prefix(" · limit resets ")
                .is_some_and(|when| !when.trim().is_empty() && !when.contains(" · "))
    })
}

/// A key the notice's waiting row offers besides Esc, which cancels the client's own wait.
/// Any other key answers a question, such as the client's offer to continue after the
/// reset.
fn waiting_row_hint(row: &str) -> bool {
    // Only reached for the two rows under a limit notice, so the allocation is rare.
    is_dialog_hint(&row.to_ascii_lowercase().replace("esc to cancel", ""))
}

/// What Claude Code draws after a request fails for a reason a resend can cure (a dropped
/// connection, an overloaded or failed server). Like the welcome example, it stands in for
/// an empty draft.
const RESEND_HINT: &str = "Resend your message to try again";

/// One of Claude Code's own placeholders for an empty editor: the welcome example or the
/// resend hint. Claude Code sets a no-break space after its mark; older clients drew a
/// plain one.
///
/// Missing for lack of ink: the client draws its placeholder dim, and the grid does not
/// keep that. It does keep the cursor, and the client holds its insertion point on the
/// placeholder's first letter, where typing the same words would never leave it.
/// [`Composer::placeholder`] says where that is, and only a reader that knows the cursor
/// counts the placeholder as an empty editor. The suggestion a finished turn leaves in the
/// editor has free wording, so it cannot be told from a draft without ink and reads as a
/// draft.
fn placeholder(prompt: &str) -> bool {
    let Some(text) = prompt
        .strip_prefix('❯')
        .and_then(|rest| rest.strip_prefix([' ', '\u{a0}']))
        .map(str::trim_end)
    else {
        return false;
    };
    text == RESEND_HINT
        || text
            .strip_prefix("Try \"")
            .and_then(|example| example.strip_suffix('"'))
            .is_some_and(|example| !example.is_empty() && !example.contains('"'))
}

/// The composer's rows: the rule above the draft, the rule under it, and the screen's last
/// row with text.
fn composer_bounds(lines: &[String]) -> Option<(usize, usize, usize)> {
    let last = lines.iter().rposition(|l| !is_blank(l))?;
    let bottom = (last.saturating_sub(STATUS_ROWS)..=last)
        .rev()
        .find(|row| is_rule(&lines[*row]))?;
    let top = (bottom.saturating_sub(DRAFT_ROWS)..bottom)
        .rev()
        .find(|row| is_rule(&lines[*row]))?;
    Some((top, bottom, last))
}

/// The composer at the bottom of a Claude Code screen: a prompt row between two rules, with
/// nothing below the second rule that takes an answer. While it is there the keyboard goes
/// to the draft, so the rows above it are conversation whatever they say.
///
/// Claude Code 2.1.332 and later no longer ask what to do at a usage limit. The session
/// keeps its composer, and the status rows under it say that the limit stopped it and when
/// the client will continue on its own:
///
/// ```text
///   ⚠ Usage limit reached · limit resets 10pm
///     Continuing automatically at 10pm · Esc to cancel · /usage-credits to continue now
/// ```
///
/// The notice is read only on the first row under the composer, which is the client's own
/// and never conversation.
pub(crate) fn composer(lines: &[String]) -> Option<Composer> {
    let (top, bottom, last) = composer_bounds(lines)?;
    let status = &lines[bottom + 1..=last];
    let limit_notice = status.first().is_some_and(|l| limit_notice(l));
    if status.iter().enumerate().any(|(row, l)| {
        is_pointer_row(l)
            || if limit_notice && (1..=LIMIT_NOTICE_ROWS).contains(&row) {
                waiting_row_hint(l)
            } else {
                is_dialog_hint(l)
            }
    }) {
        return None;
    }
    let (prompt, more) = lines[top + 1..bottom].split_first()?;
    let prompt = prompt.strip_prefix(' ').unwrap_or(prompt);
    let mut chars = prompt.chars();
    let mark = chars.next().filter(|c| ['❯', '>', '!', '#'].contains(c))?;
    let draft = chars.as_str();
    // Claude Code sets a no-break space between its prompt mark and the draft.
    if !(draft.is_empty() || draft.starts_with(char::is_whitespace))
        || more
            .iter()
            .any(|l| !is_blank(l) && !l.starts_with(char::is_whitespace))
    {
        return None;
    }
    let single_line = matches!(mark, '❯' | '>') && more.iter().all(|l| is_blank(l));
    let empty = single_line && draft.trim().is_empty();
    // One cell a character: the first letter follows the mark and its space.
    let placeholder = (single_line && placeholder(prompt)).then(|| {
        (
            top + 1,
            lines[top + 1].chars().count() - prompt.chars().count() + 2,
        )
    });
    let working = status.iter().any(|l| contains_ci(l, "esc to interrupt"))
        || lines[top.saturating_sub(ACTIVITY_ROWS)..top]
            .iter()
            .rev()
            .find(|l| !is_blank(l) && !l.starts_with(char::is_whitespace) && !is_pointer_row(l))
            .is_some_and(|l| is_progress_row(l));
    Some(Composer {
        empty,
        placeholder,
        working,
        limit_notice,
    })
}

/// A numbered or pointed row of the limit menu, with the label a wrapped row adds to.
struct LimitChoice {
    selected: bool,
    column: usize,
    label: String,
}

/// A row of a menu: an optional pointer, an optional number of one or two digits, a label.
fn limit_choice(line: &str) -> Option<(LimitChoice, Option<usize>)> {
    let mut column = line.chars().take_while(|c| *c == ' ').count();
    let mut body = line.trim();
    let mut selected = false;
    if let Some(rest) = body.strip_prefix(POINTERS) {
        body = rest
            .strip_prefix(' ')
            .filter(|label| !label.starts_with(' '))?;
        selected = true;
        column += 2;
    }
    let (number, label) = match body.split_once(". ") {
        Some((digits, label))
            if (1..=2).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (digits.parse().ok(), label.trim_start())
        }
        _ => (None, body),
    };
    (!label.is_empty()).then(|| {
        (
            LimitChoice {
                selected,
                column,
                label: label.to_string(),
            },
            number,
        )
    })
}

/// Claude's model-limit choices are distinguished by the two wait actions. The third action
/// varies with the subscription. Only the final numbered menu is read, so quoted refusal
/// text and the wording of a payment offer cannot trigger it.
pub(crate) fn model_limit_menu(lines: &[String]) -> bool {
    const HINT: &str = "Enter to confirm · Esc to cancel";
    const STOP: &str = "Stop and wait for limit to reset";
    const WAIT: &str = "Wait here, then continue automatically at";
    let Some(last) = lines.iter().rposition(|l| !is_blank(l)) else {
        return false;
    };
    if !HINT.ends_with(lines[last].trim()) {
        return false;
    }
    // Only the footer and its adjacent choices matter. A small window can wrap each label
    // across several physical rows or clip the refusal above.
    let tail = &lines[last.saturating_sub(23)..=last];
    let mut blocks = tail.rsplit(|l| is_blank(l)).filter(|b| !b.is_empty());
    let compact = |s: &str| s.split_whitespace().collect::<String>();
    let Some(footer) = blocks.next() else {
        return false;
    };
    if compact(&footer.join(" ")) != compact(HINT) {
        return false;
    }
    let Some(block) = blocks.next() else {
        return false;
    };
    let mut choices: Vec<LimitChoice> = Vec::with_capacity(3);
    for line in block {
        let Some((row, number)) = limit_choice(line) else {
            return false;
        };
        if let Some(number) = number {
            if number != choices.len() + 1 || number > 3 {
                return false;
            }
            choices.push(row);
        } else {
            let Some(previous) = choices.last_mut() else {
                return false;
            };
            if row.selected {
                return false;
            }
            if line.starts_with(char::is_whitespace) {
                previous.label.push(' ');
            }
            previous.label.push_str(&row.label);
        }
    }
    let [first, second, third] = choices.as_slice() else {
        return false;
    };
    first.column == second.column
        && second.column == third.column
        && compact(&first.label) == compact(STOP)
        && compact(&second.label)
            .strip_prefix(&compact(WAIT))
            .is_some_and(|time| !time.is_empty())
        && choices.iter().filter(|choice| choice.selected).count() == 1
}

/// Rows of the screen's tail the older limit menu is looked for in.
const LEGACY_TAIL_ROWS: usize = 14;

/// A row under a menu that tells which keys answer it.
fn is_menu_hint(line: &str) -> bool {
    [
        "enter to confirm",
        "esc to cancel",
        "escape to cancel",
        "press enter to select",
        "press enter to confirm",
    ]
    .iter()
    .any(|hint| crate::rows::starts_with_ci(line, hint))
}

/// Older Claude Code asks what to do at a usage limit with numbered stop and payment choices
/// at the foot of the screen. The menu is the last thing drawn: under it there is at most
/// its key hint, and the composer replaces it when it closes. The choices are numbered from
/// one, the first stops and waits, and the others are the client's own payment offers.
pub(crate) fn legacy_limit_menu(lines: &[String]) -> bool {
    let mut tail: [&str; LEGACY_TAIL_ROWS] = [""; LEGACY_TAIL_ROWS];
    let mut count = 0;
    for line in lines.iter().rev() {
        let row = strip_box_frame(line);
        if row.is_empty() || is_decorative(row) {
            continue;
        }
        tail[count] = row;
        count += 1;
        if count == LEGACY_TAIL_ROWS {
            break;
        }
    }
    // `tail` runs from the screen's last row upward.
    let tail = &tail[..count];
    let Some(end) = tail.iter().position(|row| !is_menu_hint(row)) else {
        return false;
    };
    let choices = tail[end..]
        .iter()
        .take_while(|row| menu_option(row).is_some())
        .count();
    if !(2..=3).contains(&choices) {
        return false;
    }
    // Bottom up: the last choice first.
    tail[end..end + choices]
        .iter()
        .rev()
        .enumerate()
        .all(|(index, row)| {
            let Some(option) = menu_option(row) else {
                return false;
            };
            option.digit == Some(index + 1)
                && if index == 0 {
                    ["stop and wait", "stop and wait for limit to reset"]
                        .iter()
                        .any(|label| option.label.eq_ignore_ascii_case(label))
                } else {
                    [
                        "switch to usage credits",
                        "switch to usage credits (pay-as-you-go)",
                        "buy extra usage",
                        "upgrade plan",
                        "upgrade your plan",
                    ]
                    .iter()
                    .any(|label| option.label.eq_ignore_ascii_case(label))
                }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────────────────────────";
    const TRUST_ROW: &str = " Quick safety check: Is this a project you created or one you trust?";
    const HINT: &str = " Enter to confirm · Esc to cancel";

    fn screen(rows: &[&str]) -> Vec<String> {
        rows.iter().map(|row| (*row).to_string()).collect()
    }

    /// The client's question about /work/app in its frame, with `choices` under it.
    fn question(choices: &[&str]) -> Vec<String> {
        let mut rows = vec![
            RULE,
            " Accessing workspace:",
            "",
            " /work/app",
            "",
            TRUST_ROW,
            "",
        ];
        rows.extend_from_slice(choices);
        rows.extend_from_slice(&["", HINT, "", ""]);
        screen(&rows)
    }

    fn accept_row(prefix: &str) -> String {
        format!("{prefix}{ACCEPT_LABEL}")
    }

    /// The reading where the terminal's width is not known: (folder, selected, accept).
    fn read(rows: &[String]) -> Option<(String, usize, usize)> {
        folder_question(rows, None).map(|q| (q.folder, q.selected, q.accept))
    }

    fn row_with(rows: &[String], text: &str) -> usize {
        rows.iter()
            .position(|row| row.contains(text))
            .unwrap_or_else(|| panic!("no row has {text}"))
    }

    fn accepting(label: &str) -> bool {
        choice_words(label).is_some_and(|words| accepts(&words))
    }

    fn declining(label: &str) -> bool {
        choice_words(label).is_some_and(|words| declines(&words))
    }

    #[test]
    fn the_question_is_read_from_the_last_block_on_the_screen() {
        let found = read(&question(&[" ❯ No, exit", &accept_row("   ")])).unwrap();
        assert_eq!(found, ("/work/app".to_string(), 0, 1));

        let moved = read(&question(&["   No, exit", &accept_row(" ❯ ")])).unwrap();
        assert_eq!((moved.1, moved.2), (1, 1));

        // Older clients put the accepting choice first and number both.
        let numbered = read(&question(&[&accept_row(" ❯ 1. "), "   2. No, exit"])).unwrap();
        assert_eq!((numbered.1, numbered.2), (0, 0));

        // The hint is optional, and blank rows can sit above it.
        let mut bare = question(&[" ❯ No, exit", &accept_row("   ")]);
        bare.truncate(row_with(&bare, "Esc to cancel") - 1);
        assert!(read(&bare).is_some());
        let mut spaced = question(&[" ❯ No, exit", &accept_row("   ")]);
        let hint = row_with(&spaced, "Esc to cancel");
        spaced.insert(hint, String::new());
        assert!(read(&spaced).is_some());
        // The choices need no blank row above them.
        let mut tight = question(&[" ❯ No, exit", &accept_row("   ")]);
        tight.remove(row_with(&tight, "No, exit") - 1);
        assert!(read(&tight).is_some());
    }

    #[test]
    fn a_choice_is_read_by_what_it_grants() {
        for label in [
            "No",
            "No, exit",
            "No, exit Claude Code",
            "no, EXIT",
            "No, quit",
            "No, exit Claude",
            "No. Quit Claude Code.",
        ] {
            assert!(declining(label), "{label}");
        }
        for label in [
            "No, don't exit",
            "No, continue without these permissions",
            "Exit",
            "Not now, exit",
            "No, exit the client",
            "No,exit",
            "No, exit 2",
        ] {
            assert!(!declining(label), "{label}");
        }
        for label in [
            ACCEPT_LABEL,
            "Yes, trust this folder",
            "Yes, proceed",
            "Yes, continue",
            "YES, TRUST IT",
            "Yes, I trust this directory",
            "Yes, I trust the workspace",
            "Yes, trust this project",
            "Yes, I trust this folder.",
        ] {
            assert!(accepting(label), "{label}");
        }
        for label in [
            "Yes",
            "Yes, I accept",
            "Trust and continue",
            "Sure, trust it",
            "Yes, I trust this folder and every subfolder",
            "Yes, trust this folder and bypass permissions",
            "Yes, trust and skip permission prompts",
            "Yes, trust this folder and run its hooks without asking",
            "Yes, trust and turn on auto mode",
            "Yes, proceed without permission checks",
            "Yes, trust these folders",
            "Yes, trust this whole drive",
            "Yes, trust this computer",
            "Yes, trust /",
            "Yes, trust the folders above it",
            "Yes, trust for good",
            "Yes, I trust these settings",
            "Yes, don't trust this folder",
            "Yes, trust it always",
            "Yes,I trust this folder",
            "Yes, I trust this folder for 30 days",
            // Letters that only look like ASCII ones, fullwidth forms, format characters and
            // a no-break space.
            "Yes, I trust this folder and \u{435}very subfolder",
            "Yes, I trust this f\u{43e}lder",
            "Yes, I trust \u{ff41}\u{ff4c}\u{ff4c} folders",
            "Yes, I trust this folder and a\u{200c}ll subfolders",
            "Yes, I tr\u{2060}ust this folder",
            "Yes, I trust this\u{a0}folder",
        ] {
            assert!(!accepting(label), "{label}");
            assert!(!declining(label), "{label}");
        }
    }

    #[test]
    fn at_most_one_row_under_the_choices_and_it_names_a_key() {
        let mut rows = question(&[" ❯ No, exit", &accept_row("   ")]);
        let hint = row_with(&rows, "Esc to cancel");
        for named in [
            " ↑/↓ to choose · Enter to answer",
            " Esc to cancel",
            " Press Tab to switch",
            " Return to confirm",
            " ESCAPE to leave",
        ] {
            rows[hint] = named.into();
            assert!(read(&rows).is_some(), "{named}");
        }
        for other in [
            " This also trusts every folder on this computer.",
            " Press Ctrl-C again to exit",
            " Entering this folder trusts it",
            " 3. Cancel",
        ] {
            rows[hint] = other.into();
            assert_eq!(read(&rows), None, "{other}");
        }
        rows[hint] = " ↑/↓ to choose".into();
        rows[hint + 1] = " Enter to answer".into();
        assert_eq!(read(&rows), None, "two rows of text");
    }

    #[test]
    fn the_dialog_starts_at_its_rule_with_nothing_drawn_between() {
        let live = question(&[" ❯ No, exit", &accept_row("   ")]);
        // A short terminal scrolled the rule away.
        assert_eq!(read(&live[1..]), None);
        let first = row_with(&live, "No, exit");
        for between in [
            "────────────────── Settings ──────────────────",
            "   ────────────────────",
            "╭──────────────────────────────╮",
            " ❯ 1. Yes",
            " Press ❯ to go on",
        ] {
            let mut rows = live.clone();
            rows.insert(first - 1, between.into());
            assert_eq!(read(&rows), None, "{between}");
        }
        // Another dialog drawn under a trust frame that was never cleared.
        let mut managed = live.clone();
        managed.splice(
            first - 1..first + 2,
            screen(&[
                "",
                " Managed settings require approval",
                "",
                " ❯ No, exit Claude Code",
                "   Yes, I trust these settings",
            ]),
        );
        assert_eq!(read(&managed), None);
        // The rule is looked for this far up and no further.
        let mut warned = live.clone();
        warned.splice(
            6..6,
            std::iter::repeat_n(" ⚠ A warning".to_string(), RULE_REACH - 7),
        );
        assert!(read(&warned).is_some());
        warned.insert(6, " ⚠ A warning".into());
        assert_eq!(read(&warned), None);
    }

    #[test]
    fn the_title_can_say_anything_and_the_folder_is_never_guessed() {
        let reworded = screen(&[
            RULE,
            " Trust this workspace?",
            "",
            " /work/app",
            "",
            " Before you start: do you know who wrote the code here?",
            " ⚠ Its settings run hooks without asking.",
            "",
            " ❯ No, exit Claude Code",
            "   Yes, trust this folder",
            "",
            " ↑/↓ to choose · Enter to answer",
        ]);
        assert_eq!(read(&reworded), Some(("/work/app".to_string(), 0, 1)));

        // A title that wraps stays title.
        let wrapped = screen(&[
            RULE,
            " Do you trust the files in this",
            " folder?",
            "",
            " /work/app",
            "",
            " ❯ 1. Yes, proceed",
            "   2. No, exit",
            "",
            HINT,
        ]);
        assert_eq!(read(&wrapped), Some(("/work/app".to_string(), 0, 0)));

        // The question asks about trust, and the folder's own name does not count.
        let mut untrusted = question(&[" ❯ No, exit", &accept_row("   ")]);
        let body = row_with(&untrusted, "Quick safety check");
        untrusted[body] = " Quick safety check: Is this a project you created?".into();
        assert_eq!(read(&untrusted), None);
        let folder = row_with(&untrusted, "/work/app");
        untrusted[folder] = " /work/trusted".into();
        assert_eq!(read(&untrusted), None);
        untrusted[body] = " Trusting this folder loads its settings.".into();
        assert!(read(&untrusted).is_some());
        untrusted[body] = " Untrusted code can run here.".into();
        assert_eq!(read(&untrusted), None);

        // The title is the row under the rule. A folder never takes its place, and a
        // question that shows no folder is not read.
        let live = question(&[" ❯ No, exit", &accept_row("   ")]);
        let mut untitled = live.clone();
        untitled.drain(1..3);
        assert_eq!(read(&untitled), None);
        let mut blank_title = live.clone();
        blank_title.remove(1);
        assert_eq!(read(&blank_title), None);
        let mut folderless = live.clone();
        folderless.remove(row_with(&folderless, "/work/app"));
        assert_eq!(read(&folderless), None);

        // A wrapped name is read whole.
        let mut long = live.clone();
        let prefix = format!("/work/{}a long na", "a".repeat(43));
        long[folder] = format!(" {prefix}");
        long.insert(folder + 1, " me/app".into());
        assert_eq!(read(&long).unwrap().0, format!("{prefix}me/app"));
        // A home folder is the name the client shows. A shortened one is never read.
        let mut home = live.clone();
        home[folder] = " ~/work/app".into();
        assert_eq!(read(&home).unwrap().0, "~/work/app");
        home[folder] = " /work/…/app".into();
        assert_eq!(read(&home), None);

        // A compact layout has no blank rows. A row with room for the next row's first word
        // ended its paragraph, so the question is not read as part of the folder.
        let compact = screen(&[
            RULE,
            " Trust this workspace?",
            " /work/app",
            " Do you trust the code here?",
            "",
            " ❯ No, exit",
            &accept_row("   "),
        ]);
        assert_eq!(read(&compact).unwrap().0, "/work/app");
        // A name the client broke at the frame's width, inside a word or at a space, goes on.
        let long = format!("/work/{}", "a".repeat(52));
        let spaced = format!("/work/{} {}/app", "a".repeat(40), "b".repeat(15));
        for (rows, folder) in [
            ([format!(" {long}"), " /app".into()], format!("{long}/app")),
            (
                [
                    format!(" /work/{}", "a".repeat(40)),
                    format!(" {}/app", "b".repeat(15)),
                ],
                spaced,
            ),
        ] {
            let wrapped = screen(&[
                RULE,
                " Trust this workspace?",
                &rows[0],
                &rows[1],
                " Do you trust the code here?",
                "",
                " ❯ No, exit",
                &accept_row("   "),
            ]);
            assert_eq!(read(&wrapped).unwrap().0, folder, "{folder}");
        }
    }

    #[test]
    fn a_choice_or_hint_at_the_terminals_edge_may_have_been_cut_off() {
        let mut rows = question(&[" ❯ No, exit", &accept_row("   ")]);
        let hint = row_with(&rows, "Esc to cancel");
        rows[hint] = " Enter to confirm".into();
        // The accepting choice is 27 columns wide.
        assert!(folder_question(&rows, Some(28)).is_some());
        assert!(folder_question(&rows, Some(27)).is_none());
        // Blank cells at the edge are not text.
        rows[hint] = format!(" Enter to confirm{}", " ".repeat(11));
        assert!(folder_question(&rows, Some(28)).is_some());
        rows[hint] = " Enter to confirm · Esc to c".into();
        assert!(folder_question(&rows, Some(28)).is_none());
        // Nothing is known about the edge without the width.
        assert!(read(&rows).is_some());
    }

    #[test]
    fn an_accepting_choice_that_may_still_be_drawn_needs_the_clients_own_label() {
        // Nothing under the choices: the last row can stop short of a wider grant.
        let mut rows = question(&[" ❯ No, exit", "   Yes, trust this folder"]);
        assert!(read(&rows).is_some());
        let hint = row_with(&rows, "Esc to cancel");
        rows.truncate(hint - 1);
        assert_eq!(read(&rows), None);
        for drawn in ["Yes, I trust", "Yes, I trust this fold"] {
            rows[hint - 2] = format!("   {drawn}");
            assert_eq!(read(&rows), None, "{drawn}");
        }
        rows[hint - 2] = accept_row("   ");
        assert!(read(&rows).is_some());
        // An accepting choice above the last row is drawn in full.
        let first = question(&[" ❯ 1. Yes, proceed", "   2. No, exit"]);
        assert!(read(&first[..first.len() - 4]).is_some());
    }

    #[test]
    fn text_below_the_choices_means_nobody_is_being_asked() {
        let live = question(&[" ❯ No, exit", &accept_row("   ")]);
        // The client leaves the dead question on screen after Esc and prints why it quit.
        let mut exited = live.clone();
        exited.truncate(exited.len() - 2);
        exited.push(String::new());
        exited.push("Claude Code didn't start because this folder was declined.".into());
        exited.push("Run claude again and choose Yes, or run it in another folder.".into());
        assert_eq!(read(&exited), None);

        let mut with_prompt = live.clone();
        with_prompt.truncate(with_prompt.len() - 2);
        with_prompt.push("me@host app %".into());
        assert_eq!(read(&with_prompt), None);

        let mut quoted = live.clone();
        quoted.truncate(quoted.len() - 2);
        quoted.extend(screen(&["", RULE, "❯ ", RULE, "  ⏵⏵ auto mode on"]));
        assert_eq!(read(&quoted), None);
        assert!(composer(&quoted).is_some());
    }

    #[test]
    fn rows_that_only_resemble_the_choices_are_not_a_question() {
        let accept = accept_row("   ");
        for choices in [
            vec!["   No, exit", accept.as_str()],
            vec![" ❯ No, exit", &accept_row(" ❯ ")],
            vec![" ❯ No, exit", &accept_row("     ")],
            vec![" ❯ Maybe later", accept.as_str()],
            vec![" ❯ No, exit", &format!("{accept} and every subfolder")],
            vec![" ❯ No, exit", &accept_row("   Sure. ")],
            vec![" ❯ 1. No, exit", accept.as_str()],
            vec![" ❯ 2. No, exit", &accept_row("   1. ")],
            vec![" ❯ No, exit"],
            vec![" ❯  No, exit", accept.as_str()],
            vec![" › No, exit", accept.as_str()],
            vec![" > No, exit", accept.as_str()],
        ] {
            assert_eq!(read(&question(&choices)), None, "{choices:?}");
        }
        assert_eq!(read(&[]), None);
        assert_eq!(read(&screen(&["", ""])), None);
        // Exactly two choices: a third one is never left for the pointer to land on.
        let third = question(&[" ❯ No, exit", &accept, "   Yes, for this session only"]);
        assert_eq!(read(&third), None);
        let middle = question(&["   No, exit", &accept_row(" ❯ "), "   No, quit"]);
        assert_eq!(read(&middle), None);
        // The client's variant that continues without the folder's permissions does not exit.
        let backstop = question(&[" ❯ No, continue without these permissions", &accept]);
        assert_eq!(read(&backstop), None);
    }

    fn composed(above: &[&str], draft: &[&str], status: &[&str]) -> Vec<String> {
        let mut rows = above.to_vec();
        rows.push(RULE);
        rows.extend_from_slice(draft);
        rows.push(RULE);
        rows.extend_from_slice(status);
        rows.extend_from_slice(&["", ""]);
        screen(&rows)
    }

    const STATUS: [&str; 5] = [
        "  week 12% (resets Mon 23:00)",
        "  ⏵⏵ auto mode on (shift+tab to cycle)",
        "",
        "  ⏺ main",
        "  ◯ general-purpose  Build the work queue   13m 20s · ↓ 217.2k tokens",
    ];

    const IDLE: Composer = Composer {
        empty: true,
        placeholder: None,
        working: false,
        limit_notice: false,
    };

    #[test]
    fn the_composer_is_found_under_any_status_rows() {
        let idle = ["⏺ Done.", "", "✻ Cooked for 1m 6s", ""];
        assert_eq!(composer(&composed(&idle, &["❯ "], &STATUS)), Some(IDLE));
        // The client's own separator is a no-break space. Older clients drew a plain one.
        for bare in ["❯\u{a0}", "❯", ">"] {
            assert_eq!(
                composer(&composed(&idle, &[bare], &[])),
                Some(IDLE),
                "{bare:?}"
            );
        }
        // The client's own placeholders stand in for an empty draft, where the insertion
        // point is on their first letter. The rows say where that is.
        for (placeholder, column) in [
            ("❯\u{a0}Try \"fix lint errors\"", 2),
            ("❯ Try \"how does main.rs work?\"", 2),
            ("❯ Resend your message to try again", 2),
            (" ❯ Try \"fix lint errors\"", 3),
        ] {
            assert_eq!(
                composer(&composed(&idle, &[placeholder], &STATUS)),
                Some(Composer {
                    empty: false,
                    placeholder: Some((idle.len() + 1, column)),
                    ..IDLE
                }),
                "{placeholder:?}"
            );
        }
        for draft in [
            &["❯ fix the build"][..],
            &["❯\u{a0}fix the build"],
            &["❯ first line", "  second line"],
            &["❯ Press up to edit queued messages"],
            &["❯ Try \"a\" and \"b\""],
            &["❯ Try this"],
            &["! ls -la"],
            &["# remember this"],
        ] {
            assert_eq!(
                composer(&composed(&idle, draft, &STATUS)),
                Some(Composer {
                    empty: false,
                    ..IDLE
                }),
                "{draft:?}"
            );
        }
        let named = "──────────────────────────────────────── release notes ──";
        let mut rows = composed(&idle, &["❯ "], &STATUS);
        let top = rows.iter().position(|l| l == RULE).unwrap();
        rows[top] = named.into();
        assert!(composer(&rows).is_some_and(|c| c.empty));
    }

    #[test]
    fn a_turn_in_progress_shows_above_the_composer_or_in_its_status() {
        let working = |above: &[&str], draft: &[&str], status: &[&str]| {
            composer(&composed(above, draft, status)).map(|c| c.working)
        };
        let spinning = [
            "⏺ Reading the file.",
            "",
            "· Generating… (42m 29s · ↓ 24.0k tokens)",
            "  ⎿  Tip: Use /btw to ask a quick side question",
            "",
        ];
        assert_eq!(working(&spinning, &["❯ "], &STATUS), Some(true));
        let tasks = [
            "✶ Fixing bug #12 in the parser… (3s)",
            "  ⎿  ☐ Reproduce",
            "     ☐ Fix",
            "",
        ];
        assert_eq!(working(&tasks, &["❯ next"], &STATUS), Some(true));
        assert_eq!(working(&["✻ Pondering…", ""], &["❯ "], &[]), Some(true));
        // A message sent during the turn waits under the progress row.
        let queued = ["· Generating… (4s)", "", "❯ stop", ""];
        assert_eq!(working(&queued, &["❯ "], &STATUS), Some(true));
        let interruptible = ["  ⏵⏵ auto mode on · esc to interrupt"];
        assert_eq!(working(&["⏺ Hi"], &["❯ "], &interruptible), Some(true));

        for settled in [
            &["⏺ Done.", "", "✻ Cooked for 1m 6s", ""][..],
            &["⏺ Done.", "", "✻ Cooked for 42m", ""],
            &[
                "⏺ The spinner said Generating… (really)",
                "  and stopped.",
                "",
            ],
            &["⏺ Waiting…", ""],
            &["✻ Conversation compacted (ctrl+o for history)", ""],
            &["· Generating…and more", ""],
        ] {
            assert_eq!(
                working(settled, &["❯ "], &STATUS),
                Some(false),
                "{settled:?}"
            );
        }
        assert_eq!(composer(&screen(&["$ ls", "a b c", "$"])), None);
    }

    #[test]
    fn a_screen_that_takes_an_answer_is_not_a_composer() {
        let idle = ["⏺ Done.", ""];
        // A menu or a key hint below the second rule has the keyboard.
        for status in [
            &[
                "   4. Chat about this",
                "",
                " Enter to select · Esc to cancel",
            ][..],
            &[" ❯ 1. Yes", "   2. No"],
            &[" > Resume this session"],
            &[" Continue? [y/n]"],
        ] {
            assert_eq!(
                composer(&composed(&idle, &["❯ "], status)),
                None,
                "{status:?}"
            );
        }
        // One rule opens a dialog. It does not make a composer.
        let dialog = screen(&[
            RULE,
            " Bash command",
            "",
            "   make test",
            "",
            " ❯ 1. Yes",
            "   2. No",
        ]);
        assert_eq!(composer(&dialog), None);
        assert_eq!(
            composer(&question(&[" ❯ No, exit", &accept_row("   ")])),
            None
        );
        // The row under the first rule must be the prompt.
        assert_eq!(
            composer(&composed(&idle, &["  quoted text"], &STATUS)),
            None
        );
        assert_eq!(composer(&composed(&idle, &["❯draft"], &STATUS)), None);
        assert_eq!(composer(&composed(&idle, &["❯ one", "two"], &STATUS)), None);
        assert_eq!(composer(&composed(&idle, &[], &STATUS)), None);
        // A rule in a reply is indented with the reply.
        let reply = screen(&[
            "⏺ Before",
            "  ────────────────────",
            "  after",
            "  ────────────────────",
            "  end",
        ]);
        assert_eq!(composer(&reply), None);
    }

    #[test]
    fn the_limit_notice_is_read_only_on_the_first_row_under_the_composer() {
        const NOTICE: &str = "  ⚠ Usage limit reached · limit resets 10pm";
        const WAITING: &str =
            "    Continuing automatically at 10pm · Esc to cancel · /usage-credits to continue now";
        let noticed = |status: &[&str]| {
            composer(&composed(&["⏺ Done."], &["❯ "], status)).map(|c| c.limit_notice)
        };
        assert_eq!(noticed(&[NOTICE, WAITING]), Some(true));
        assert_eq!(noticed(&[NOTICE]), Some(true));
        assert_eq!(noticed(&["  Usage limit reached"]), Some(true));
        // The waiting row can wrap once.
        assert_eq!(
            noticed(&[
                NOTICE,
                "    Continuing automatically at 10pm ·",
                "    Esc to cancel · /usage-credits to continue now",
            ]),
            Some(true)
        );
        // A notice that says more does not stop the session.
        for other in [
            "  ⚠ Usage limit reached · limit resets 10pm · wrapping up",
            "  ⚠ Usage limit reached soon",
            "  ⚠ Usage limit reached · limit resets ",
            "  Approaching usage limit · resets 10pm",
        ] {
            assert_eq!(noticed(&[other]), Some(false), "{other}");
        }
        // Lower down it is some other status row.
        assert_eq!(noticed(&["  ⏵⏵ auto mode on", NOTICE]), Some(false));
        // A question under the notice takes the keyboard.
        assert_eq!(
            noticed(&[NOTICE, "    Enter to confirm · Esc to cancel"]),
            None
        );
        assert_eq!(noticed(&[NOTICE, WAITING, " ❯ 1. Continue now"]), None);
        // Above the composer the same words are conversation.
        let quoted = composed(&[NOTICE, WAITING], &["❯ "], &STATUS);
        assert_eq!(composer(&quoted), Some(IDLE));
    }

    #[test]
    fn the_model_limit_menu_is_the_last_block_on_the_screen() {
        let menu = [
            "  You've hit your limit for this model.",
            "",
            " ❯ 1. Stop and wait for limit to reset",
            "   2. Wait here, then continue automatically at 10pm",
            "   3. Switch to usage credits",
            "",
            " Enter to confirm · Esc to cancel",
        ];
        assert!(model_limit_menu(&screen(&menu)));
        // The pointer can be on any choice, and a narrow terminal wraps a label.
        let mut moved = menu;
        moved[2] = "   1. Stop and wait for limit to reset";
        moved[3] = " ❯ 2. Wait here, then continue automatically at 10pm";
        assert!(model_limit_menu(&screen(&moved)));
        let wrapped = [
            " ❯ 1. Stop and wait for limit to",
            "      reset",
            "   2. Wait here, then continue",
            "      automatically at 10pm",
            "   3. Upgrade your plan",
            "",
            " Enter to confirm · Esc to",
            " cancel",
        ];
        assert!(model_limit_menu(&screen(&wrapped)));

        for (row, text) in [
            (2, "   1. Stop and wait for limit to reset"),
            (2, " ❯ 1. Stop"),
            (3, "   2. Wait here, then continue automatically at"),
            (3, " ❯ 2. Wait here, then continue automatically at 10pm"),
            (4, "   4. Switch to usage credits"),
            (6, " Press any key"),
        ] {
            let mut rows = menu;
            rows[row] = text;
            assert!(!model_limit_menu(&screen(&rows)), "{text}");
        }
        // Quoted above a composer, the menu is not the last block.
        let mut quoted = menu.to_vec();
        quoted.extend_from_slice(&["", RULE, "❯ ", RULE]);
        assert!(!model_limit_menu(&screen(&quoted)));
        assert!(!model_limit_menu(&[]));
    }

    #[test]
    fn the_older_limit_menu_has_the_clients_own_numbered_choices() {
        let asked = |rows: &[&str]| legacy_limit_menu(&screen(rows));
        assert!(asked(&[
            "  Usage limit reached. What do you want to do?",
            "",
            " ❯ 1. Stop and wait",
            "   2. Switch to usage credits",
        ]));
        assert!(asked(&[
            "│ ❯ 1. Stop and wait for limit to reset │",
            "│   2. Buy extra usage                  │",
            "│   3. Upgrade plan                     │",
            "╰───────────────────────────────────────╯",
            "  Enter to confirm · Esc to cancel",
        ]));
        for rows in [
            // One choice, or four.
            &[" ❯ 1. Stop and wait"][..],
            &[
                " ❯ 1. Stop and wait",
                "   2. Upgrade plan",
                "   3. Buy extra usage",
                "   4. Upgrade your plan",
            ],
            // Not numbered from one, or not the client's labels.
            &[" ❯ 2. Stop and wait", "   3. Upgrade plan"],
            &[" ❯ Stop and wait", "   Upgrade plan"],
            &[" ❯ 1. Stop and wait", "   2. Keep going"],
            &[" ❯ 1. Stop and think", "   2. Upgrade plan"],
            // Something was drawn after the menu.
            &[
                " ❯ 1. Stop and wait",
                "   2. Upgrade plan",
                "",
                RULE,
                "❯ ",
                RULE,
            ],
            &[" ❯ 1. Stop and wait", "   2. Upgrade plan", "me@host app %"],
            &[],
        ] {
            assert!(!asked(rows), "{rows:?}");
        }
    }
}
