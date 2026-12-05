//! Recordings of the three clients' screens, replayed byte for byte.
//!
//! Each `.raw` file in `fixtures/` is what a client wrote to a 120x40 terminal, up to the
//! moment it waited. Only names were changed (a folder's path, a marker word in a prompt),
//! each to a neutral one of the same length, so every cursor position in a recording still
//! holds.
//!
//! - `claude-folder-question-120x40.raw`: Claude Code asks about the folder, pointer on
//!   "No, exit".
//! - `antigravity-folder-question-120x40.raw`: Antigravity asks, pointer on the accepting
//!   choice.
//! - `codex-idle-120x40.raw`: Codex 0.174 asked nothing and reached its empty editor.
//! - `codex-folder-question-120x40.raw`, `codex-folder-question-moved-120x40.raw`: Codex
//!   0.169 asks about the folder, and the same after Down moved its pointer.
//! - `antigravity-command-approval-120x40.raw`: Antigravity 1.5.22 runs a turn and asks to
//!   run a command.
//! - `antigravity-conversation-120x40.raw`: Antigravity 1.5.22 asks about the folder, is
//!   answered, runs a turn and returns to its empty composer.

use vapor_vt::{
    AntigravityState, ClaudeCodeState, CodexState, FolderQuestion, FolderStep, ProviderKind,
    ScreenClassification, VtScreen, classify, read_folder_question,
};

const CLAUDE: &[u8] = include_bytes!("fixtures/claude-folder-question-120x40.raw");
const ANTIGRAVITY: &[u8] = include_bytes!("fixtures/antigravity-folder-question-120x40.raw");
const CODEX: &[u8] = include_bytes!("fixtures/codex-idle-120x40.raw");
const CODEX_QUESTION: &[u8] = include_bytes!("fixtures/codex-folder-question-120x40.raw");
const CODEX_QUESTION_MOVED: &[u8] =
    include_bytes!("fixtures/codex-folder-question-moved-120x40.raw");
const ANTIGRAVITY_APPROVAL: &[u8] =
    include_bytes!("fixtures/antigravity-command-approval-120x40.raw");
const ANTIGRAVITY_CONVERSATION: &[u8] =
    include_bytes!("fixtures/antigravity-conversation-120x40.raw");

const FOLDERS: &str = "/private/tmp/vapor-fixture/screen-emulator-120x40";
const PROVIDERS: [ProviderKind; 3] = [
    ProviderKind::ClaudeCode,
    ProviderKind::Codex,
    ProviderKind::Antigravity,
];

fn replayed(recording: &[u8]) -> VtScreen {
    let mut screen = VtScreen::new(40, 120, 0);
    screen.feed(recording);
    screen
}

/// Every state the screen reads as while the recording arrives a byte at a time, in order
/// of first appearance, and every folder question read on the way. A read that ends inside
/// an escape sequence is `Unknown`, so a screen goes back to `Unknown` between frames.
fn passed_through(
    provider: ProviderKind,
    recording: &[u8],
) -> (Vec<ScreenClassification>, Vec<FolderQuestion>) {
    let mut screen = VtScreen::new(40, 120, 0);
    let (mut states, mut questions) = (Vec::new(), Vec::new());
    let mut epoch = None;
    for byte in recording {
        screen.feed(std::slice::from_ref(byte));
        // A reading depends on the rows and on whether a frame is whole.
        let now = (screen.screen_epoch, screen.frame_complete());
        if epoch == Some(now) {
            continue;
        }
        epoch = Some(now);
        let state = classify(provider, &screen);
        if !states.contains(&state) {
            states.push(state);
        }
        if let Some(question) = read_folder_question(provider, &screen)
            && questions.last() != Some(&question)
        {
            questions.push(question);
        }
    }
    (states, questions)
}

#[test]
fn claude_codes_folder_question_is_read_and_takes_down_then_enter() {
    let mut screen = replayed(CLAUDE);
    let folder = format!("{FOLDERS}/probe-claude-cwd");
    let question = read_folder_question(ProviderKind::ClaudeCode, &screen).expect("the question");
    assert_eq!(
        question,
        FolderQuestion {
            provider: ProviderKind::ClaudeCode,
            folders: vec![folder.clone()],
            selected: 0,
            accept: 1,
            choice_count: 2,
        }
    );
    assert_eq!(question.names_only(&[&folder]), Some(true));
    assert_eq!(question.names_only(&["/somewhere/else"]), Some(false));
    // Enter here would answer "No, exit". The pointer has to move first.
    assert_eq!(question.next_step(), FolderStep::MoveDown);
    assert_eq!(
        classify(ProviderKind::ClaudeCode, &screen),
        ScreenClassification::ClaudeCode(ClaudeCodeState::FolderTrustDialog)
    );

    // Not recorded: the client's redraw after the Down key, as it repaints the two rows.
    let lines = screen.visible_lines();
    let no = lines.iter().position(|row| row == " ❯ No, exit").unwrap();
    assert_eq!(lines[no + 1], "   Yes, I trust this folder");
    screen.feed(
        format!(
            "\x1b[{};1H   No, exit\x1b[K\x1b[{};1H ❯ Yes, I trust this folder\x1b[K",
            no + 1,
            no + 2
        )
        .as_bytes(),
    );
    let moved = read_folder_question(ProviderKind::ClaudeCode, &screen).expect("the question");
    assert_eq!((moved.selected, moved.accept), (1, 1));
    assert_eq!(moved.next_step(), FolderStep::Confirm);
}

#[test]
fn antigravitys_folder_question_is_read_and_takes_enter() {
    let screen = replayed(ANTIGRAVITY);
    let folder = format!("{FOLDERS}/probe-agy-cwd");
    let question = read_folder_question(ProviderKind::Antigravity, &screen).expect("the question");
    assert_eq!(
        question,
        FolderQuestion {
            provider: ProviderKind::Antigravity,
            folders: vec![folder.clone()],
            selected: 0,
            accept: 0,
            choice_count: 2,
        }
    );
    assert_eq!(question.names_only(&[&folder]), Some(true));
    assert_eq!(question.next_step(), FolderStep::Confirm);
    assert_eq!(
        classify(ProviderKind::Antigravity, &screen),
        ScreenClassification::Antigravity(AntigravityState::WorkspaceTrustDialog)
    );
}

#[test]
fn codex_at_its_empty_editor_asks_nothing() {
    let screen = replayed(CODEX);
    assert_eq!(read_folder_question(ProviderKind::Codex, &screen), None);
    assert_eq!(
        classify(ProviderKind::Codex, &screen),
        ScreenClassification::Codex(CodexState::EmptyInputBox)
    );
}

#[test]
fn a_recording_is_only_ever_read_by_its_own_clients_reader() {
    for (own, recording) in [
        (ProviderKind::ClaudeCode, CLAUDE),
        (ProviderKind::Antigravity, ANTIGRAVITY),
        (ProviderKind::Codex, CODEX),
    ] {
        let screen = replayed(recording);
        for provider in PROVIDERS {
            if provider == own {
                continue;
            }
            assert_eq!(
                read_folder_question(provider, &screen),
                None,
                "{own:?} read as {provider:?}"
            );
            let unknown = match provider {
                ProviderKind::ClaudeCode => {
                    ScreenClassification::ClaudeCode(ClaudeCodeState::Unknown)
                }
                ProviderKind::Codex => ScreenClassification::Codex(CodexState::Unknown),
                ProviderKind::Antigravity => {
                    ScreenClassification::Antigravity(AntigravityState::Unknown)
                }
            };
            assert_eq!(
                classify(provider, &screen),
                unknown,
                "{own:?} read as {provider:?}"
            );
        }
    }
}

#[test]
fn a_recording_cut_off_at_any_byte_never_reads_as_another_state() {
    // Claude Code draws the question in one go: unknown until it is whole.
    let (states, questions) = passed_through(ProviderKind::ClaudeCode, CLAUDE);
    assert_eq!(
        states,
        [
            ScreenClassification::ClaudeCode(ClaudeCodeState::Unknown),
            ScreenClassification::ClaudeCode(ClaudeCodeState::FolderTrustDialog),
        ]
    );
    assert_eq!(
        questions,
        [read_folder_question(ProviderKind::ClaudeCode, &replayed(CLAUDE)).unwrap()]
    );

    // Antigravity signs in first, then asks.
    let (states, questions) = passed_through(ProviderKind::Antigravity, ANTIGRAVITY);
    assert_eq!(
        states,
        [
            ScreenClassification::Antigravity(AntigravityState::Unknown),
            ScreenClassification::Antigravity(AntigravityState::WorkspaceTrustDialog),
        ]
    );
    assert_eq!(
        questions,
        [read_folder_question(ProviderKind::Antigravity, &replayed(ANTIGRAVITY)).unwrap()]
    );

    // Codex paints a loading screen shaped like its editor, without the model, before it
    // decides whether to ask about the folder. That screen is not an empty editor: a
    // prompt typed into it would land in whatever comes next.
    let (states, questions) = passed_through(ProviderKind::Codex, CODEX);
    assert_eq!(
        states,
        [
            ScreenClassification::Codex(CodexState::Unknown),
            ScreenClassification::Codex(CodexState::EmptyInputBox),
        ]
    );
    assert_eq!(questions, []);
}

#[test]
fn codexs_folder_question_is_read_and_takes_enter_or_the_way_back_up() {
    let folder = "/Volumes/vt-corpus-recordings/codex-0.169.0-folder-question-checks/proj-a";
    let asked = FolderQuestion {
        provider: ProviderKind::Codex,
        folders: vec![folder.to_owned()],
        selected: 0,
        accept: 0,
        choice_count: 2,
    };
    let screen = replayed(CODEX_QUESTION);
    let question = read_folder_question(ProviderKind::Codex, &screen).expect("the question");
    assert_eq!(question, asked);
    assert_eq!(question.names_only(&[folder]), Some(true));
    assert_eq!(question.next_step(), FolderStep::Confirm);
    // `CodexState` has no state for the question. It is not an editor, idle or otherwise.
    assert_eq!(
        classify(ProviderKind::Codex, &screen),
        ScreenClassification::Codex(CodexState::Unknown)
    );
    let (states, questions) = passed_through(ProviderKind::Codex, CODEX_QUESTION);
    assert_eq!(states, [ScreenClassification::Codex(CodexState::Unknown)]);
    assert_eq!(questions, std::slice::from_ref(&asked));

    // Down moved the pointer to "Back". Enter there would leave: the way back is up.
    let moved = read_folder_question(ProviderKind::Codex, &replayed(CODEX_QUESTION_MOVED))
        .expect("the question");
    assert_eq!(
        moved,
        FolderQuestion {
            selected: 1,
            ..asked.clone()
        }
    );
    assert_eq!(moved.next_step(), FolderStep::MoveUp);
    let (states, questions) = passed_through(ProviderKind::Codex, CODEX_QUESTION_MOVED);
    assert_eq!(states, [ScreenClassification::Codex(CodexState::Unknown)]);
    assert_eq!(questions, [asked, moved]);
}

#[test]
fn antigravitys_command_approval_is_read_at_the_end_of_a_turn() {
    use AntigravityState::{CommandApprovalPrompt, EmptyInputBox, Unknown, Working};
    let screen = replayed(ANTIGRAVITY_APPROVAL);
    assert_eq!(
        classify(ProviderKind::Antigravity, &screen),
        ScreenClassification::Antigravity(CommandApprovalPrompt)
    );
    assert_eq!(
        read_folder_question(ProviderKind::Antigravity, &screen),
        None
    );
    let (states, questions) = passed_through(ProviderKind::Antigravity, ANTIGRAVITY_APPROVAL);
    assert_eq!(
        states,
        [Unknown, EmptyInputBox, Working, CommandApprovalPrompt]
            .map(ScreenClassification::Antigravity)
    );
    assert_eq!(questions, []);
}

#[test]
fn antigravitys_answered_question_left_on_the_screen_is_not_asked_again() {
    use AntigravityState::{EmptyInputBox, Unknown, Working, WorkspaceTrustDialog};
    let screen = replayed(ANTIGRAVITY_CONVERSATION);
    // The grid still shows the question's rows at the top: the client moved on without
    // erasing them from this screen. Its composer under them is what the screen waits on.
    let lines = screen.visible_lines();
    assert_eq!(lines[4], "Do you trust the contents of this project?");
    assert_eq!(lines[8], "> Yes, I trust this folder");
    assert_eq!(
        classify(ProviderKind::Antigravity, &screen),
        ScreenClassification::Antigravity(EmptyInputBox)
    );
    assert_eq!(
        read_folder_question(ProviderKind::Antigravity, &screen),
        None
    );

    let (states, questions) = passed_through(ProviderKind::Antigravity, ANTIGRAVITY_CONVERSATION);
    assert_eq!(
        states,
        [Unknown, WorkspaceTrustDialog, EmptyInputBox, Working]
            .map(ScreenClassification::Antigravity)
    );
    // Asked once, about one folder, with the pointer where the client put it.
    assert_eq!(
        questions,
        [FolderQuestion {
            provider: ProviderKind::Antigravity,
            folders: vec!["/tmp/synthetic-antigravity/work-clean".to_owned()],
            selected: 0,
            accept: 0,
            choice_count: 2,
        }]
    );
}
