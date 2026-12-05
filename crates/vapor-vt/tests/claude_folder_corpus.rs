//! Claude Code's folder question, read from a corpus of screens the way a session reads a
//! live screen before it answers. The format is in the header of
//! fixtures/claude-folder-question-corpus.txt.

use vapor_vt::{
    ClaudeCodeState, FolderQuestion, FolderStep, ProviderKind, VtScreen, classify_claude_code,
    read_folder_question, read_folder_question_lines,
};

const CORPUS: &str = include_str!("fixtures/claude-folder-question-corpus.txt");
/// Fields only an accepted case states.
const ANSWER: [&str; 4] = ["choices", "selected", "accepts", "key"];

struct Case {
    name: String,
    fields: Vec<(String, String)>,
    rows: Vec<String>,
}

impl Case {
    fn field(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(field, _)| field == key)
            .map(|(_, value)| value.as_str())
    }

    fn required(&self, key: &str) -> &str {
        self.field(key)
            .unwrap_or_else(|| panic!("{}: no {key}", self.name))
    }

    fn number(&self, key: &str) -> usize {
        self.required(key)
            .parse()
            .unwrap_or_else(|_| panic!("{}: {key} is not a number", self.name))
    }
}

/// `\u{XXXX}` stands for the character with that code point.
fn decode(row: &str) -> String {
    let mut out = String::new();
    let mut rest = row;
    while let Some(at) = rest.find("\\u{") {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 3..];
        let end = tail.find('}').expect("an escape ends with }");
        let code = u32::from_str_radix(&tail[..end], 16).expect("an escape is hexadecimal");
        out.push(char::from_u32(code).expect("an escape names a character"));
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

fn cases() -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();
    let mut in_rows = false;
    for line in CORPUS.lines() {
        if let Some(name) = line.strip_prefix("=== ") {
            cases.push(Case {
                name: name.to_owned(),
                fields: Vec::new(),
                rows: Vec::new(),
            });
            in_rows = false;
            continue;
        }
        let Some(case) = cases.last_mut() else {
            assert!(
                line.is_empty() || line.starts_with('#'),
                "before the first case: {line}"
            );
            continue;
        };
        if in_rows {
            case.rows.push(decode(line));
        } else if line == "---" {
            in_rows = true;
        } else {
            let (field, value) = line
                .split_once(": ")
                .unwrap_or_else(|| panic!("{}: {line}", case.name));
            case.fields.push((field.to_owned(), value.to_owned()));
        }
    }
    for case in &mut cases {
        while case.rows.last().is_some_and(String::is_empty) {
            case.rows.pop();
        }
    }
    cases
}

/// The case's rows on a terminal of its width, and that terminal after the case's resize.
fn drawn(case: &Case) -> Result<VtScreen, String> {
    let columns = case.number("columns");
    let height = case.rows.len() + 2;
    let mut vt = VtScreen::new(height, columns, 0);
    vt.feed(case.rows.join("\r\n").as_bytes());
    let mut shown = vt.visible_lines();
    shown.truncate(case.rows.len());
    if shown != case.rows {
        return Err(format!("the rows do not fit {columns} columns: {shown:#?}"));
    }
    if let Some(width) = case.field("resize") {
        vt.resize(height, width.parse().unwrap());
    }
    Ok(vt)
}

fn check(case: &Case) -> Result<(), String> {
    let vt = drawn(case)?;
    let folder = case.required("folder");
    let read = read_folder_question(ProviderKind::ClaudeCode, &vt);
    // The classifier's dialog state is the same reading.
    let dialog = classify_claude_code(&vt) == ClaudeCodeState::FolderTrustDialog;
    if dialog != read.is_some() {
        return Err(format!("classified as a dialog: {dialog}, read: {read:?}"));
    }
    if case.field("resize").is_none() {
        let lines =
            read_folder_question_lines(ProviderKind::ClaudeCode, &vt.visible_lines(), vt.cols());
        if lines != read {
            return Err(format!("the rows alone read as {lines:?}"));
        }
    }
    let answered = read.filter(|question| question.names_only(&[folder]) == Some(true));
    let states_an_answer = ANSWER.iter().any(|field| case.field(field).is_some());
    match (case.required("expect"), answered) {
        ("refuse", _) if states_an_answer => Err("a refused case states an answer".into()),
        ("refuse", None) => Ok(()),
        ("refuse", Some(question)) => Err(format!("answered: {question:?}")),
        ("accept", _) if case.field("resize").is_some() => {
            Err("nothing is answered right after a resize".into())
        }
        ("accept", None) => Err("not answered".into()),
        ("accept", Some(question)) => check_answer(case, &question),
        (other, _) => Err(format!("expect: {other}")),
    }
}

/// The reading and the next key the case states.
fn check_answer(case: &Case, question: &FolderQuestion) -> Result<(), String> {
    let choices: Vec<&str> = case.required("choices").split(" | ").collect();
    if question.choice_count != choices.len() {
        return Err(format!("{} choices", question.choice_count));
    }
    // The reading keeps positions, not labels. The labels the case states are on its rows.
    for choice in &choices {
        if !case.rows.iter().any(|row| row.ends_with(choice)) {
            return Err(format!("no row ends with {choice:?}"));
        }
    }
    let indices = (case.number("selected") - 1, case.number("accepts") - 1);
    if (question.selected, question.accept) != indices {
        return Err(format!(
            "selected {} and accepts {}",
            question.selected + 1,
            question.accept + 1
        ));
    }
    let key = match case.required("key") {
        "down" => FolderStep::MoveDown,
        "up" => FolderStep::MoveUp,
        "enter" => FolderStep::Confirm,
        other => return Err(format!("key: {other} (a digit is never sent)")),
    };
    if question.next_step() != key {
        return Err(format!("next key {:?}", question.next_step()));
    }
    // Enter only ever answers with the pointer on the accepting choice.
    if (key == FolderStep::Confirm) != (question.selected == question.accept) {
        return Err("Enter away from the accepting choice".into());
    }
    Ok(())
}

#[test]
fn every_screen_in_the_corpus_is_answered_or_left_alone_as_it_states() {
    let cases = cases();
    let mut names: Vec<&str> = cases.iter().map(|case| case.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), cases.len(), "every case has its own name");
    let accepted = cases
        .iter()
        .filter(|case| case.field("expect") == Some("accept"))
        .count();
    assert_eq!((cases.len(), accepted), (108, 31), "the corpus is whole");
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|case| check(case).err().map(|why| format!("{}: {why}", case.name)))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn only_a_question_about_another_folder_is_left_to_the_callers_comparison() {
    // These screens are a real question about some other folder. Refusing them is the
    // caller's comparison (`FolderQuestion::names_only`), not the reading. Keep them few and
    // known, so a reader that starts leaning on the caller is noticed.
    let by_folder_alone: Vec<String> = cases()
        .iter()
        .filter(|case| case.field("expect") == Some("refuse"))
        .filter(|case| {
            drawn(case)
                .ok()
                .and_then(|vt| read_folder_question(ProviderKind::ClaudeCode, &vt))
                .is_some()
        })
        .map(|case| case.name.clone())
        .collect();
    assert_eq!(
        by_folder_alone,
        [
            "different-folder",
            "folder-cut-short",
            "wrapped-folder-missing-a-row",
            "interior-space-changes-session-folder",
        ]
    );
}
