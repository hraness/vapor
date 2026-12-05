//! Property tests for the screen readers on rows no client ever drew.

use proptest::prelude::*;
use vapor_vt::{
    AntigravityState, ClaudeCodeState, CodexState, ProviderKind, VtScreen, classify,
    classify_antigravity_lines, classify_claude_code_lines, classify_codex_lines,
    read_folder_question, read_folder_question_lines,
};

const RULE: &str = "────────────────────────────────────────────────────────────────────────";

/// Rows of the dialogs, notices and composers the readers look for, and rows near them.
const FRAGMENTS: &[&str] = &[
    "",
    RULE,
    "────────────",
    "╭──────────────╮",
    "│ ❯            │",
    "╰──────────────╯",
    "❯ ",
    "❯ fix the build",
    "› ",
    "› Ask Codex to do anything",
    "› fix the build",
    ">",
    "> fix the build",
    "  ? for shortcuts",
    "? for shortcuts                  auto · Gemini 4 Carbon · medium",
    "esc to cancel                    auto · Gemini 4 Carbon · medium",
    "  esc to interrupt",
    "  GPT-6.2-Astra high · ~/work",
    "  ← for agents · ? for shortcuts",
    "  ⏵⏵ auto mode on (shift+tab to cycle)",
    "✽ Thinking… (12s · ↓ 1.2k tokens · esc to interrupt)",
    "✻ Cooked for 42m",
    "• Working (12s • esc to interrupt)",
    "• Done.",
    "⏺ Done.",
    "⣷  Generating...",
    "You've hit your usage limit",
    "■ You've hit your usage limit. Try again at 3:13 PM.",
    "■ You’ve hit your usage limit. Try again later.",
    "You've reached your usage limit for today.",
    "5-hour limit reached. Upgrade to continue.",
    "  ⚠ Usage limit reached · limit resets 10pm",
    "    Continuing automatically at 10pm · Esc to cancel",
    "limit resets 10pm",
    "Waiting for reset...",
    " You've hit your limit for this model.",
    " ❯ 1. Stop and wait for limit to reset",
    "   1. Stop and wait for limit to reset",
    "   2. Wait here, then continue automatically at 10pm",
    "   3. Switch to usage credits",
    "   2. Switch to usage credits (pay-as-you-go)",
    " Enter to confirm · Esc to cancel",
    "Do you trust the files in this folder?",
    " ❯ 1. Yes, proceed",
    "   2. No, exit",
    " Accessing workspace:",
    " /tmp/vapor-fixture/project",
    " Quick safety check: Is this a project you created or one you trust?",
    " ❯ No, exit",
    "   No, exit",
    "   Yes, I trust this folder",
    " ❯ Yes, I trust this folder",
    "  Folder access",
    "  /tmp/vapor-fixture/project",
    "  Trust this folder? Codex can read, edit, and run files.",
    "› 1. Trust and continue",
    "  1. Trust and continue",
    "  2. Back to Agent Command Center",
    "  enter continue · esc back",
    "Accessing workspace:",
    "/tmp/vapor-fixture/project",
    "Do you trust the contents of this project?",
    "> Yes, I trust this folder",
    "  No, exit",
    "  ↑/↓ Navigate · enter Confirm",
    "Approve command? Yes / No",
    "Requesting permission for:",
    "Run this command?",
    "> 1. Yes, run command",
    "  2. Yes, and always allow in this conversation",
    "  3. Yes, and always allow for commands that start with 'cargo'",
    "  4. No, cancel",
    "  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command",
    "esc to cancel",
    "Usage limit reached",
    "Request a limit increase from your owner to continue using codex. Request increase?",
    "› 1. Yes (y)",
    "  2. No (default) (n)",
    "  enter select · esc back",
    "Approaching rate limits",
    "Switch to gpt-6.2-mini for lower credit usage?",
    "› 1. Switch to gpt-6.2-mini",
    "  2. Keep current model",
    "  3. Keep current model (never show again)",
];

fn row() -> impl Strategy<Value = String> {
    prop_oneof![
        4 => prop::sample::select(FRAGMENTS).prop_map(str::to_owned),
        // A fragment at another column, as a quote or a tool's output would put it.
        2 => (0usize..6, prop::sample::select(FRAGMENTS))
            .prop_map(|(indent, row)| format!("{}{row}", " ".repeat(indent))),
        1 => "[ -~]{0,60}",
        // Anything at all: wide, combining, invisible and lookalike characters.
        1 => "\\PC{0,40}",
        1 => any::<String>(),
    ]
}

/// Whole screens' worth of rows in the order a client draws them: on their own, each of
/// these is a dialog, a limit or a composer.
const BLOCKS: &[&[&str]] = &[
    // Claude Code: the folder question, its older layout, both limit menus, and a composer
    // waiting at the limit.
    &[
        RULE,
        " Accessing workspace:",
        "",
        " /tmp/vapor-fixture/project",
        "",
        " Quick safety check: Is this a project you created or one you trust?",
        "",
        " ❯ No, exit",
        "   Yes, I trust this folder",
        "",
        " Enter to confirm · Esc to cancel",
    ],
    &[
        RULE,
        " Do you trust the files in this folder?",
        "",
        " /tmp/vapor-fixture/project",
        "",
        " ❯ 1. Yes, proceed",
        "   2. No, exit",
        "",
        " Enter to confirm · Esc to cancel",
    ],
    &[
        " You've hit your limit for this model.",
        "",
        " ❯ 1. Stop and wait for limit to reset",
        "   2. Wait here, then continue automatically at 10pm",
        "   3. Switch to usage credits",
        "",
        " Enter to confirm · Esc to cancel",
    ],
    &[
        " ❯ 1. Stop and wait for limit to reset",
        "   2. Switch to usage credits (pay-as-you-go)",
        "   3. Upgrade your plan",
    ],
    &[
        RULE,
        "❯ ",
        RULE,
        "  ⚠ Usage limit reached · limit resets 10pm",
        "    Continuing automatically at 10pm · Esc to cancel",
    ],
    // Codex: the folder question, the refusal above an editor, and both limit pickers.
    &[
        "  Folder access",
        "  /tmp/vapor-fixture/project",
        "",
        "  Trust this folder? Codex can read, edit, and run files.",
        "",
        "› 1. Trust and continue",
        "  2. Back to Agent Command Center",
        "",
        "  enter continue · esc back",
    ],
    &[
        "■ You’ve hit your usage limit. Try again at 3:13 PM.",
        "",
        "› Ask Codex to do anything",
        "",
        "  GPT-6.2-Astra high · ~/work",
    ],
    &[
        "Usage limit reached",
        "Request a limit increase from your owner to continue using codex. Request increase?",
        "",
        "› 1. Yes (y)",
        "  2. No (default) (n)",
        "",
        "  enter select · esc back",
    ],
    &[
        "■ You've hit your usage limit. Try again at 3:13 PM.",
        "",
        "  Approaching rate limits",
        "  Switch to gpt-6.2-mini for lower credit usage?",
        "",
        "› 1. Switch to gpt-6.2-mini",
        "  2. Keep current model",
        "  3. Keep current model (never show again)",
        "",
        "  enter select · esc back",
    ],
    // Antigravity: the folder question and the command approval.
    &[
        "Accessing workspace:",
        "",
        "/tmp/vapor-fixture/project",
        "",
        "Do you trust the contents of this project?",
        "",
        "> Yes, I trust this folder",
        "  No, exit",
        "",
        "  ↑/↓ Navigate · enter Confirm",
    ],
    &[
        "Requesting permission for:",
        "   cargo test",
        "",
        "Run this command?",
        "> 1. Yes, run command",
        "  2. Yes, and always allow in this conversation",
        "  3. Yes, and always allow for commands that start with 'cargo'",
        "  4. No, cancel",
        "",
        "  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command",
        "esc to cancel",
    ],
];

/// Rows in sequence: single rows, and whole blocks in the order a client draws them.
fn rows(most: usize) -> impl Strategy<Value = Vec<String>> {
    let chunk = prop_oneof![
        3 => row().prop_map(|row| vec![row]),
        1 => prop::sample::select(BLOCKS)
            .prop_map(|block| block.iter().map(|row| (*row).to_owned()).collect()),
    ];
    prop::collection::vec(chunk, 0..=most / 3)
        .prop_map(|chunks| chunks.into_iter().flatten().collect())
}

const PROVIDERS: [ProviderKind; 3] = [
    ProviderKind::ClaudeCode,
    ProviderKind::Codex,
    ProviderKind::Antigravity,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Live {
    Idle,
    Working,
    Draft,
}

/// The bottom of a client's screen: a turn's status when one runs, and its composer.
fn composer(provider: ProviderKind, live: Live) -> Vec<&'static str> {
    let working = live == Live::Working;
    let draft = live == Live::Draft;
    let mut bottom = Vec::new();
    match provider {
        ProviderKind::ClaudeCode => {
            if working {
                bottom.extend(["✽ Thinking… (12s · ↓ 1.2k tokens · esc to interrupt)", ""]);
            }
            bottom.extend([
                RULE,
                if draft { "❯ fix the build" } else { "❯ " },
                RULE,
                "  ? for shortcuts",
            ]);
        }
        ProviderKind::Codex => {
            if working {
                bottom.extend(["• Working (12s • esc to interrupt)", ""]);
            }
            bottom.extend([
                if draft {
                    "› fix the build"
                } else {
                    "› Ask Codex to do anything"
                },
                "",
                "  GPT-6.2-Astra high · ~/work",
                "  ← for agents · ? for shortcuts",
            ]);
        }
        ProviderKind::Antigravity => {
            if working {
                bottom.push("⣷  Generating...");
            }
            bottom.extend([
                RULE,
                if draft { "> fix the build" } else { ">" },
                RULE,
                if working {
                    "esc to cancel                    auto · Gemini 4 Carbon · medium"
                } else {
                    "? for shortcuts                  auto · Gemini 4 Carbon · medium"
                },
            ]);
        }
    }
    bottom
}

/// Whether `lines` read as a dialog or a limit, and whether they read as an empty composer.
fn read(provider: ProviderKind, lines: &[String]) -> (bool, bool) {
    match provider {
        ProviderKind::ClaudeCode => {
            let state = classify_claude_code_lines(lines);
            (
                matches!(
                    state,
                    ClaudeCodeState::FolderTrustDialog
                        | ClaudeCodeState::LimitDialog
                        | ClaudeCodeState::ClientResetWait
                ),
                state == ClaudeCodeState::EmptyInputBox,
            )
        }
        ProviderKind::Codex => {
            let state = classify_codex_lines(lines);
            (
                state == CodexState::UsageLimitRefusal,
                state == CodexState::EmptyInputBox,
            )
        }
        ProviderKind::Antigravity => {
            let state = classify_antigravity_lines(lines);
            (
                matches!(
                    state,
                    AntigravityState::WorkspaceTrustDialog
                        | AntigravityState::CommandApprovalPrompt
                ),
                state == AntigravityState::EmptyInputBox,
            )
        }
    }
}

/// The generator has teeth: every block, alone on a screen, is read as a dialog or a limit
/// by one of the readers. The property below is that none is once a composer is under it.
#[test]
fn every_block_alone_is_a_dialog_or_a_limit() {
    for block in BLOCKS {
        let lines: Vec<String> = block.iter().map(|row| (*row).to_owned()).collect();
        let read_by_some = PROVIDERS.iter().any(|provider| {
            read(*provider, &lines).0
                || read_folder_question_lines(*provider, &lines, 200).is_some()
        });
        assert!(read_by_some, "{block:#?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn readers_never_panic_on_arbitrary_rows(lines in rows(48), cols in 0usize..=160) {
        for provider in PROVIDERS {
            let _ = read(provider, &lines);
            if let Some(question) = read_folder_question_lines(provider, &lines, cols) {
                prop_assert!(question.selected < question.choice_count);
                prop_assert!(question.accept < question.choice_count);
                let _ = question.next_step().key_bytes();
                let _ = question.names_only(&lines);
                // Width only ever takes a reading away.
                let wide = read_folder_question_lines(provider, &lines, usize::MAX);
                prop_assert_eq!(wide.as_ref(), Some(&question));
            }
        }
    }

    /// Text above a live composer is conversation: whatever it says, the screen is not a
    /// dialog and not a limit, and a typed draft is never an empty composer.
    #[test]
    fn rows_above_a_live_composer_never_read_as_a_dialog_or_a_limit(
        above in rows(40),
        live in prop::sample::select(vec![Live::Idle, Live::Working, Live::Draft]),
        indent in 1usize..=4,
        drawn in any::<bool>(),
    ) {
        for provider in PROVIDERS {
            let mut lines = above.clone();
            match provider {
                // Claude Code and Antigravity: any rows at all, right above the composer.
                ProviderKind::ClaudeCode | ProviderKind::Antigravity => {}
                // Codex draws its own refusal from the first column directly above its
                // editor, and that row there is its limit state by design. Codex indents
                // everything it quotes, or the client's next block follows.
                ProviderKind::Codex if drawn => {
                    lines.extend(["• That is the whole file.".to_owned(), String::new()]);
                }
                ProviderKind::Codex => {
                    for line in &mut lines {
                        line.insert_str(0, &" ".repeat(indent));
                    }
                }
            }
            lines.extend(composer(provider, live).iter().map(|row| (*row).to_owned()));

            let (dialog_or_limit, empty) = read(provider, &lines);
            prop_assert!(!dialog_or_limit, "{:?} {:?}: {:#?}", provider, live, lines);
            prop_assert!(!(live == Live::Draft && empty), "{:?}: {:#?}", provider, lines);
            for reader in PROVIDERS {
                prop_assert_eq!(read_folder_question_lines(reader, &lines, 200), None);
            }

            // The same rows drawn on a terminal, where long ones wrap.
            let mut screen = VtScreen::new(lines.len() + 8, 100, 0);
            screen.feed(lines.join("\r\n").as_bytes());
            let (dialog_or_limit, empty) = read(provider, &screen.visible_lines());
            prop_assert!(!dialog_or_limit, "{:?} {:?} drawn: {:#?}", provider, live, lines);
            prop_assert!(!(live == Live::Draft && empty), "{:?} drawn: {:#?}", provider, lines);
            prop_assert_eq!(read_folder_question(provider, &screen), None);
            let _ = classify(provider, &screen);
        }
    }
}
