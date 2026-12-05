//! One canonical frame for each screen state the classifiers recognise.
//!
//! Simulators and mock CLIs need screens that classify the way the real clients' screens
//! do. Each constant here is a whole frame: clear the screen, home the cursor, then the rows
//! a client draws, separated by `\r\n`. Fed to a [`crate::VtScreen`] at least 60 columns
//! wide and 12 rows tall, each classifies as its name says; the crate's tests hold them to
//! that.
//!
//! The layouts are the clients' own, reduced to the rows a reading depends on. They are not
//! recordings.

/// Claude Code with an empty composer: `ClaudeCodeState::EmptyInputBox`.
pub const CLAUDE_IDLE: &str = "\x1b[2J\x1b[H⏺ Done.\r\n\r\n────────────────────────────────────────\r\n❯ \r\n────────────────────────────────────────\r\n  ? for shortcuts";

/// Claude Code with a turn in progress: `ClaudeCodeState::Working`.
pub const CLAUDE_WORKING: &str = "\x1b[2J\x1b[H✽ Thinking… (12s · ↓ 1.2k tokens)\r\n\r\n────────────────────────────────────────\r\n❯ \r\n────────────────────────────────────────\r\n  esc to interrupt";

/// Claude Code waiting at its usage limit under an empty composer:
/// `ClaudeCodeState::ClientResetWait`.
pub const CLAUDE_LIMIT_WAIT: &str = "\x1b[2J\x1b[H⏺ Done.\r\n\r\n────────────────────────────────────────\r\n❯ \r\n────────────────────────────────────────\r\n  ⚠ Usage limit reached · limit resets 10pm\r\n    Continuing automatically at 10pm · Esc to cancel";

/// Claude Code asking what to do at a model's limit: `ClaudeCodeState::LimitDialog`.
pub const CLAUDE_LIMIT_MENU: &str = "\x1b[2J\x1b[H You've hit your limit for this model.\r\n\r\n ❯ 1. Stop and wait for limit to reset\r\n   2. Wait here, then continue automatically at 10pm\r\n   3. Switch to usage credits\r\n\r\n Enter to confirm · Esc to cancel";

/// Claude Code's folder question about [`FOLDER`], pointer on "No, exit":
/// `ClaudeCodeState::FolderTrustDialog`. Accepting takes Down, then Enter.
pub const CLAUDE_FOLDER_QUESTION: &str = "\x1b[2J\x1b[H────────────────────────────────────────\r\n Accessing workspace:\r\n\r\n /tmp/vapor-fixture/project\r\n\r\n Quick safety check: Is this a project you trust?\r\n\r\n ❯ No, exit\r\n   Yes, I trust this folder\r\n\r\n Enter to confirm · Esc to cancel";

/// Codex with an empty editor: `CodexState::EmptyInputBox`.
pub const CODEX_IDLE: &str = "\x1b[2J\x1b[H• Done.\r\n\r\n› Ask Codex to do anything\r\n\r\n  GPT-6.2-Astra high · ~/work\r\n  ← for agents · ? for shortcuts";

/// Codex with a turn in progress: `CodexState::Working`.
pub const CODEX_WORKING: &str = "\x1b[2J\x1b[H• Working (12s • esc to interrupt)\r\n\r\n› Ask Codex to do anything\r\n\r\n  GPT-6.2-Astra high · ~/work\r\n  ← for agents · ? for shortcuts";

/// Codex refusing a turn at its usage limit: `CodexState::UsageLimitRefusal`.
pub const CODEX_USAGE_LIMIT: &str = "\x1b[2J\x1b[H■ You’ve hit your usage limit. Try again at 3:13 PM.\r\n\r\n› Ask Codex to do anything\r\n\r\n  GPT-6.2-Astra high · ~/work\r\n  ← for agents · ? for shortcuts";

/// Codex's folder question about [`FOLDER`], pointer on the accepting choice. `CodexState`
/// has no state for it (it classifies as `Unknown`); [`crate::read_folder_question`] reads
/// it. Accepting takes Enter.
pub const CODEX_FOLDER_QUESTION: &str = "\x1b[2J\x1b[H\r\n  Folder access\r\n  /tmp/vapor-fixture/project\r\n\r\n  Trust this folder? Codex can read, edit, and run files.\r\n\r\n› 1. Trust and continue\r\n  2. Back to Agent Command Center\r\n\r\n  enter continue · esc back";

/// Antigravity with an empty composer: `AntigravityState::EmptyInputBox`.
pub const ANTIGRAVITY_IDLE: &str = "\x1b[2J\x1b[H────────────────────────────────────────\r\n>\r\n────────────────────────────────────────\r\n? for shortcuts       auto · Gemini 4 Carbon · medium";

/// Antigravity with a turn in progress: `AntigravityState::Working`.
pub const ANTIGRAVITY_WORKING: &str = "\x1b[2J\x1b[H⣷  Generating...\r\n────────────────────────────────────────\r\n>\r\n────────────────────────────────────────\r\nesc to cancel         auto · Gemini 4 Carbon · medium";

/// Antigravity's folder question about [`FOLDER`], pointer on the accepting choice:
/// `AntigravityState::WorkspaceTrustDialog`. Accepting takes Enter.
pub const ANTIGRAVITY_FOLDER_QUESTION: &str = "\x1b[2J\x1b[HAccessing workspace:\r\n\r\n/tmp/vapor-fixture/project\r\n\r\nDo you trust the contents of this project?\r\n\r\n> Yes, I trust this folder\r\n  No, exit\r\n\r\n  ↑/↓ Navigate · enter Confirm";

/// Antigravity asking to run a command: `AntigravityState::CommandApprovalPrompt`.
pub const ANTIGRAVITY_COMMAND_APPROVAL: &str = "\x1b[2J\x1b[HRequesting permission for:\r\n   ls\r\n\r\nRun this command?\r\n> 1. Yes, run command\r\n  2. Yes, and always allow in this conversation\r\n  3. Yes, and always allow for commands like 'ls'\r\n  4. No, cancel\r\n\r\n  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\r\nesc to cancel         auto · Gemini 4 Carbon · medium";

/// The folder the folder-question samples name.
pub const FOLDER: &str = "/tmp/vapor-fixture/project";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AntigravityState, ClaudeCodeState, CodexState, FolderStep, ProviderKind,
        ScreenClassification, VtScreen, classify, read_folder_question,
    };

    fn shown(frame: &str) -> VtScreen {
        // The smallest screen the samples promise to fit.
        let mut screen = VtScreen::new(12, 60, 0);
        screen.feed(frame.as_bytes());
        assert!(
            frame.split("\r\n").count() <= 12
                && frame
                    .trim_start_matches("\x1b[2J\x1b[H")
                    .split("\r\n")
                    .all(|row| row.chars().count() < 60),
            "a sample fits 60 columns by 12 rows"
        );
        screen
    }

    fn samples() -> [(ProviderKind, &'static str, ScreenClassification); 13] {
        use ScreenClassification::{Antigravity, ClaudeCode, Codex};
        [
            (
                ProviderKind::ClaudeCode,
                CLAUDE_IDLE,
                ClaudeCode(ClaudeCodeState::EmptyInputBox),
            ),
            (
                ProviderKind::ClaudeCode,
                CLAUDE_WORKING,
                ClaudeCode(ClaudeCodeState::Working),
            ),
            (
                ProviderKind::ClaudeCode,
                CLAUDE_LIMIT_WAIT,
                ClaudeCode(ClaudeCodeState::ClientResetWait),
            ),
            (
                ProviderKind::ClaudeCode,
                CLAUDE_LIMIT_MENU,
                ClaudeCode(ClaudeCodeState::LimitDialog),
            ),
            (
                ProviderKind::ClaudeCode,
                CLAUDE_FOLDER_QUESTION,
                ClaudeCode(ClaudeCodeState::FolderTrustDialog),
            ),
            (
                ProviderKind::Codex,
                CODEX_IDLE,
                Codex(CodexState::EmptyInputBox),
            ),
            (
                ProviderKind::Codex,
                CODEX_WORKING,
                Codex(CodexState::Working),
            ),
            (
                ProviderKind::Codex,
                CODEX_USAGE_LIMIT,
                Codex(CodexState::UsageLimitRefusal),
            ),
            (
                ProviderKind::Codex,
                CODEX_FOLDER_QUESTION,
                Codex(CodexState::Unknown),
            ),
            (
                ProviderKind::Antigravity,
                ANTIGRAVITY_IDLE,
                Antigravity(AntigravityState::EmptyInputBox),
            ),
            (
                ProviderKind::Antigravity,
                ANTIGRAVITY_WORKING,
                Antigravity(AntigravityState::Working),
            ),
            (
                ProviderKind::Antigravity,
                ANTIGRAVITY_FOLDER_QUESTION,
                Antigravity(AntigravityState::WorkspaceTrustDialog),
            ),
            (
                ProviderKind::Antigravity,
                ANTIGRAVITY_COMMAND_APPROVAL,
                Antigravity(AntigravityState::CommandApprovalPrompt),
            ),
        ]
    }

    #[test]
    fn every_sample_classifies_as_its_name_says() {
        for (provider, frame, expected) in samples() {
            assert_eq!(classify(provider, &shown(frame)), expected, "{frame}");
        }
    }

    #[test]
    fn a_sample_replaces_whatever_was_drawn_however_its_bytes_arrive() {
        // A simulator feeds one frame after another to the same screen, in fragments.
        for (rows, cols) in [(12, 60), (40, 120)] {
            for (_, before, _) in samples() {
                for (provider, frame, expected) in samples() {
                    for chunk in [1, 3, 64] {
                        let mut screen = VtScreen::new(rows, cols, 16);
                        screen.feed(before.as_bytes());
                        for bytes in frame.as_bytes().chunks(chunk) {
                            screen.feed(bytes);
                        }
                        assert_eq!(
                            classify(provider, &screen),
                            expected,
                            "{frame} over {before} at {cols}x{rows}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_folder_question_samples_name_the_folder_and_the_next_key() {
        for (provider, frame, step) in [
            (
                ProviderKind::ClaudeCode,
                CLAUDE_FOLDER_QUESTION,
                FolderStep::MoveDown,
            ),
            (
                ProviderKind::Codex,
                CODEX_FOLDER_QUESTION,
                FolderStep::Confirm,
            ),
            (
                ProviderKind::Antigravity,
                ANTIGRAVITY_FOLDER_QUESTION,
                FolderStep::Confirm,
            ),
        ] {
            let question = read_folder_question(provider, &shown(frame)).expect(frame);
            assert_eq!(question.names_only(&[FOLDER]), Some(true), "{frame}");
            assert_eq!(question.next_step(), step, "{frame}");
            // No other provider's reader takes the question for its own.
            for other in [
                ProviderKind::ClaudeCode,
                ProviderKind::Codex,
                ProviderKind::Antigravity,
            ] {
                if other != provider {
                    assert_eq!(read_folder_question(other, &shown(frame)), None, "{frame}");
                }
            }
        }
    }
}
