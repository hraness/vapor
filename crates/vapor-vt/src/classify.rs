//! Provider screen classification, read from structure.
//!
//! A terminal can show any sentence. A conversation quotes a dialog, a transcript scrolls
//! past, a person pastes a refusal into a draft. So no state here is decided by whether a
//! phrase is visible. Each state has a place on the screen: a dialog is the last block
//! drawn, a composer sits above the client's own status rows, and a limit notice sits where
//! the client draws it next to that composer. Text above a live composer is conversation,
//! whatever it says.
//!
//! The per-provider modules hold the rules.

use crate::screen::VtScreen;
use crate::{antigravity_screen, claude_screen, codex_screen};

/// Supported CLI agent providers for deterministic VT screen classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProviderKind {
    ClaudeCode,
    Codex,
    Antigravity,
}

/// Deterministic screen states for Claude Code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaudeCodeState {
    LimitDialog,
    ClientResetWait,
    FolderTrustDialog,
    EmptyInputBox,
    Working,
    Unknown,
}

/// Deterministic screen states for Codex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodexState {
    UsageLimitRefusal,
    EmptyInputBox,
    Working,
    Unknown,
}

/// Deterministic screen states for Antigravity (`agy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AntigravityState {
    WorkspaceTrustDialog,
    CommandApprovalPrompt,
    EmptyInputBox,
    Working,
    Unknown,
}

/// Unified provider-tagged screen classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScreenClassification {
    ClaudeCode(ClaudeCodeState),
    Codex(CodexState),
    Antigravity(AntigravityState),
}

/// Classifies a `VtScreen` for the given `ProviderKind`.
#[must_use]
pub fn classify(provider: ProviderKind, screen: &VtScreen) -> ScreenClassification {
    match provider {
        ProviderKind::ClaudeCode => ScreenClassification::ClaudeCode(classify_claude_code(screen)),
        ProviderKind::Codex => ScreenClassification::Codex(classify_codex(screen)),
        ProviderKind::Antigravity => {
            ScreenClassification::Antigravity(classify_antigravity(screen))
        }
    }
}

/// Whether `screen` shows rows its client finished drawing for the current width. Inside a
/// synchronized update or an escape sequence the screen is a mix of two frames, and after a
/// change of width its rows are cut or padded, not redrawn. A reading of either could take
/// half a frame or a clipped row for something the client never showed, so neither is read.
fn settled(screen: &VtScreen) -> bool {
    screen.frame_complete() && screen.drawn_since_resize()
}

/// Classifies a Claude Code `VtScreen`.
///
/// A screen that is between frames, or not yet redrawn after a change of width, is
/// `Unknown`.
#[must_use]
pub fn classify_claude_code(screen: &VtScreen) -> ClaudeCodeState {
    if !settled(screen) {
        return ClaudeCodeState::Unknown;
    }
    claude_code_state(
        &screen.visible_lines(),
        Some(screen.cols()),
        Some(screen.cursor()),
    )
}

/// Classifies Claude Code screen lines directly: the whole of a terminal's screen, top to
/// bottom, of unknown width and with no cursor.
///
/// Without a cursor the client's placeholder (`Try "fix lint errors"`) cannot be told from
/// the same words typed as a draft, so an editor that shows it is `Unknown` here.
/// [`classify_claude_code`] knows the cursor and reads it as `EmptyInputBox`.
#[must_use]
pub fn classify_claude_code_lines(lines: &[String]) -> ClaudeCodeState {
    claude_code_state(lines, None, None)
}

/// - `FolderTrustDialog`: the folder question is the last block on the screen
///   ([`crate::read_folder_question`]).
/// - `ClientResetWait`: the client's usage-limit notice is on the first row under an empty
///   composer with no turn in progress.
/// - `Working`: the composer's status rows offer `esc to interrupt`, or a progress row sits
///   at the margin right above the composer.
/// - `EmptyInputBox`: the composer is empty, or holds one of the client's own placeholders
///   with the cursor on its first letter, where the client keeps it.
/// - `LimitDialog`: with no composer on screen, the screen ends in the client's limit menu.
/// - `Unknown`: anything else, a typed draft included.
fn claude_code_state(
    lines: &[String],
    columns: Option<usize>,
    cursor: Option<(usize, usize)>,
) -> ClaudeCodeState {
    if claude_screen::folder_question(lines, columns).is_some() {
        return ClaudeCodeState::FolderTrustDialog;
    }
    let composer = claude_screen::composer(lines);
    let empty = composer.is_some_and(|composer| {
        composer.empty || (cursor.is_some() && composer.placeholder == cursor)
    });
    match composer {
        Some(composer) if composer.working => ClaudeCodeState::Working,
        // A draft under the notice keeps the screen unknown: a move would discard it.
        Some(composer) if composer.limit_notice && empty => ClaudeCodeState::ClientResetWait,
        Some(composer) if composer.limit_notice => ClaudeCodeState::Unknown,
        Some(_) if empty => ClaudeCodeState::EmptyInputBox,
        Some(_) => ClaudeCodeState::Unknown,
        None if claude_screen::model_limit_menu(lines)
            || claude_screen::legacy_limit_menu(lines) =>
        {
            ClaudeCodeState::LimitDialog
        }
        None => ClaudeCodeState::Unknown,
    }
}

/// Classifies a Codex `VtScreen`.
///
/// A screen that is between frames, or not yet redrawn after a change of width, is
/// `Unknown`.
#[must_use]
pub fn classify_codex(screen: &VtScreen) -> CodexState {
    if !settled(screen) {
        return CodexState::Unknown;
    }
    classify_codex_lines(&screen.visible_lines())
}

/// Classifies Codex screen lines directly: the whole of a terminal's screen, top to bottom.
///
/// - `UsageLimitRefusal`: the client's `■ You've hit your usage limit` notice is the block
///   directly above an empty editor, or the screen ends in the model suggestion drawn under
///   that notice, or in the workspace limit picker.
/// - `Working`: the status row that ends `esc to interrupt)` is the block directly above
///   the editor.
/// - `EmptyInputBox`: an empty editor (or the `Ask Codex to do anything` placeholder) with
///   the model shown under it, no turn in progress and no dialog next to it.
/// - `Unknown`: anything else, including a typed draft and Codex's folder question, for
///   which this enum has no state ([`crate::read_folder_question`] reads it).
#[must_use]
pub fn classify_codex_lines(lines: &[String]) -> CodexState {
    match codex_screen::read(lines) {
        codex_screen::Reading::UsageLimit => CodexState::UsageLimitRefusal,
        codex_screen::Reading::Working => CodexState::Working,
        codex_screen::Reading::Idle => CodexState::EmptyInputBox,
        codex_screen::Reading::Unknown => CodexState::Unknown,
    }
}

/// Classifies an Antigravity (`agy`) `VtScreen`.
///
/// A screen that is between frames, or not yet redrawn after a change of width, is
/// `Unknown`.
#[must_use]
pub fn classify_antigravity(screen: &VtScreen) -> AntigravityState {
    if !settled(screen) {
        return AntigravityState::Unknown;
    }
    antigravity_state(&screen.visible_lines(), Some(screen.cols()))
}

/// Classifies Antigravity (`agy`) screen lines directly: the whole of a terminal's screen,
/// top to bottom, of unknown width.
#[must_use]
pub fn classify_antigravity_lines(lines: &[String]) -> AntigravityState {
    antigravity_state(lines, None)
}

/// - `WorkspaceTrustDialog`: the folder question is the last block on the screen
///   ([`crate::read_folder_question`]).
/// - `CommandApprovalPrompt`: the screen ends in the client's own four-choice command menu.
/// - `Working`: the composer sits above the `esc to cancel` footer.
/// - `EmptyInputBox`: the composer is empty, or shows the client's mode hint, above the
///   client's footer.
/// - `Unknown`: anything else, a typed draft included.
fn antigravity_state(lines: &[String], columns: Option<usize>) -> AntigravityState {
    if antigravity_screen::folder_question(lines, columns).is_some() {
        return AntigravityState::WorkspaceTrustDialog;
    }
    if antigravity_screen::command_approval(lines) {
        return AntigravityState::CommandApprovalPrompt;
    }
    match antigravity_screen::composer(lines) {
        Some(antigravity_screen::Composer::Empty) => AntigravityState::EmptyInputBox,
        Some(antigravity_screen::Composer::Working) => AntigravityState::Working,
        Some(antigravity_screen::Composer::Draft) | None => AntigravityState::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULE: &str = "────────────────────────────────────────────────────────────";

    fn feed_screen(rows: usize, cols: usize, content: &str) -> VtScreen {
        let mut s = VtScreen::new(rows, cols, 16);
        s.feed(content.as_bytes());
        s
    }

    /// A screen 100 columns wide that shows `rows`.
    fn shown(rows: &[&str]) -> VtScreen {
        feed_screen(rows.len() + 2, 100, &rows.join("\r\n"))
    }

    // The earlier versions of these tests fed one or two bare lines of wording ("5-hour
    // limit reached.", "Waiting for reset...", "│ ❯ │") and expected a state. Wording alone
    // no longer decides anything, and should not: the same lines appear in conversations.
    // Each state is now shown the way its client draws it, and the bare lines are checked to
    // read as `Unknown`.

    #[test]
    fn claude_code_states_are_read_from_realistic_screens() {
        let trust = shown(&[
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
        ]);
        assert_eq!(
            classify_claude_code(&trust),
            ClaudeCodeState::FolderTrustDialog
        );
        // The older layout: the question as the title, numbered choices, Yes first.
        let older = shown(&[
            RULE,
            " Do you trust the files in this folder?",
            "",
            " /tmp/vapor-fixture/project",
            "",
            " ❯ 1. Yes, proceed",
            "   2. No, exit",
            "",
            " Enter to confirm · Esc to cancel",
        ]);
        assert_eq!(
            classify_claude_code(&older),
            ClaudeCodeState::FolderTrustDialog
        );

        let menu = shown(&[
            " You've hit your limit for this model.",
            "",
            " ❯ 1. Stop and wait for limit to reset",
            "   2. Wait here, then continue automatically at 10pm",
            "   3. Switch to usage credits",
            "",
            " Enter to confirm · Esc to cancel",
        ]);
        assert_eq!(classify_claude_code(&menu), ClaudeCodeState::LimitDialog);

        let waiting = shown(&[
            "⏺ Done.",
            "",
            RULE,
            "❯ ",
            RULE,
            "  ⚠ Usage limit reached · limit resets 10pm",
            "    Continuing automatically at 10pm · Esc to cancel · /usage-credits to continue now",
        ]);
        assert_eq!(
            classify_claude_code(&waiting),
            ClaudeCodeState::ClientResetWait
        );

        let working = shown(&[
            "⏺ Reading the file.",
            "",
            "✽ Thinking… (12s · ↓ 1.2k tokens · esc to interrupt)",
            "",
            RULE,
            "❯ ",
            RULE,
            "  ⏵⏵ auto mode on (shift+tab to cycle)",
        ]);
        assert_eq!(classify_claude_code(&working), ClaudeCodeState::Working);

        let idle = shown(&[
            "⏺ Done.",
            "",
            "✻ Cooked for 42m",
            "",
            RULE,
            "❯ ",
            RULE,
            "  ? for shortcuts",
        ]);
        assert_eq!(classify_claude_code(&idle), ClaudeCodeState::EmptyInputBox);
        // The client's placeholder, with its insertion point on the first letter.
        let mut welcome = shown(&[RULE, "❯ Try \"fix lint errors\"", RULE, "  ? for shortcuts"]);
        welcome.feed(b"\x1b[2;3H");
        assert_eq!(
            classify_claude_code(&welcome),
            ClaudeCodeState::EmptyInputBox
        );
        // The same words typed leave the insertion point at their end, and rows read
        // without a cursor cannot tell. Neither is an empty editor.
        welcome.feed(b"\x1b[2;24H");
        assert_eq!(classify_claude_code(&welcome), ClaudeCodeState::Unknown);
        assert_eq!(
            classify_claude_code_lines(&welcome.visible_lines()),
            ClaudeCodeState::Unknown
        );

        // A typed draft is neither idle nor working, with or without the limit notice.
        let draft = shown(&["⏺ Done.", "", RULE, "❯ fix the build", RULE]);
        assert_eq!(classify_claude_code(&draft), ClaudeCodeState::Unknown);
        let draft_at_limit = shown(&[
            RULE,
            "❯ one more thing",
            RULE,
            "  ⚠ Usage limit reached · limit resets 10pm",
        ]);
        assert_eq!(
            classify_claude_code(&draft_at_limit),
            ClaudeCodeState::Unknown
        );
    }

    #[test]
    fn claude_code_wording_without_its_layout_is_unknown() {
        // What the earlier tests expected a state from.
        for bare in [
            "Do you trust the files in this folder?\r\n1. Yes, proceed\r\n2. No, exit",
            "You've reached your usage limit for today.",
            "5-hour limit reached. Upgrade to continue.",
            "You hit your limit — please wait.",
            "Waiting for reset...\r\nResets at 4:00 PM UTC",
            "✽ Thinking… (esc to interrupt)\r\n│ ❯ │",
            "╭────────────╮\r\n│ ❯          │\r\n╰────────────╯",
        ] {
            let s = feed_screen(10, 60, bare);
            assert_eq!(classify_claude_code(&s), ClaudeCodeState::Unknown, "{bare}");
        }
        // The folder question's hint says "Esc to cancel". It is a dialog, not a turn.
        let hint = feed_screen(10, 60, " Enter to confirm · Esc to cancel");
        assert_eq!(classify_claude_code(&hint), ClaudeCodeState::Unknown);
    }

    #[test]
    fn codex_states_are_read_from_realistic_screens() {
        const EDITOR: [&str; 4] = [
            "› Ask Codex to do anything",
            "",
            "  GPT-6.2-Astra high · ~/work",
            "  ← for agents · ? for shortcuts",
        ];
        let above = |rows: &[&str]| shown(&[rows, &[""], &EDITOR].concat());

        // The straight and the curly apostrophe.
        for notice in [
            "■ You've hit your usage limit. Try again later.",
            "■ You’ve hit your usage limit. Try again later.",
        ] {
            assert_eq!(
                classify_codex(&above(&[notice])),
                CodexState::UsageLimitRefusal,
                "{notice}"
            );
        }
        // A narrow terminal wraps the refusal in the middle of its opening words.
        let narrow = feed_screen(
            12,
            28,
            "■ You’ve hit your usage limit. Try again later.\r\n\r\n› Ask Codex to do anything\r\n\r\n  GPT-6.2-Astra high · ~",
        );
        assert_eq!(narrow.visible_lines()[1], "t. Try again later.");
        assert_eq!(classify_codex(&narrow), CodexState::UsageLimitRefusal);

        assert_eq!(
            classify_codex(&above(&["• Working (12s • esc to interrupt)"])),
            CodexState::Working
        );
        assert_eq!(
            classify_codex(&above(&["• All checks pass."])),
            CodexState::EmptyInputBox
        );
        let bare_prompt = shown(&["› ", "", "  GPT-6.2-Astra high · ~/work"]);
        assert_eq!(classify_codex(&bare_prompt), CodexState::EmptyInputBox);
        let draft = shown(&["› fix the build", "", "  GPT-6.2-Astra high · ~/work"]);
        assert_eq!(classify_codex(&draft), CodexState::Unknown);
    }

    #[test]
    fn codex_wording_without_its_layout_is_unknown() {
        // What the earlier tests expected a state from: the refusal with no editor under
        // it, a spinner row with no editor, and a prompt mark with no model under it.
        for bare in [
            "■ You've hit your usage limit. Try again later.",
            "■ You’ve hit your usage limit.",
            "⠋ Working... (esc to interrupt)",
            "› ",
        ] {
            let s = feed_screen(10, 60, bare);
            assert_eq!(classify_codex(&s), CodexState::Unknown, "{bare}");
        }
    }

    #[test]
    fn antigravity_states_are_read_from_realistic_screens() {
        const FOOTER: &str =
            "? for shortcuts                       auto · Gemini 4 Carbon · medium";
        const WORKING: &str =
            "esc to cancel                         auto · Gemini 4 Carbon · medium";
        let trust = shown(&[
            "Accessing workspace:",
            "",
            "/tmp/vapor-fixture/project",
            "",
            "Do you trust the contents of this project?",
            "",
            "Antigravity CLI requires permission to read, edit, and execute files here.",
            "",
            "> Yes, I trust this folder",
            "  No, exit",
            "",
            "  ↑/↓ Navigate · enter Confirm",
        ]);
        assert_eq!(
            classify_antigravity(&trust),
            AntigravityState::WorkspaceTrustDialog
        );

        let approval = shown(&[
            "Requesting permission for:",
            "   cargo test",
            "",
            "Run this command?",
            "> 1. Yes, run command",
            "  2. Yes, and always allow in this conversation for commands that start with 'cargo'",
            "  3. Yes, and always allow for commands that start with 'cargo' (Persist to settings.json)",
            "  4. No, cancel",
            "",
            "  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command",
            WORKING,
        ]);
        assert_eq!(
            classify_antigravity(&approval),
            AntigravityState::CommandApprovalPrompt
        );

        let working = shown(&["⣷  Generating...", RULE, ">", RULE, WORKING]);
        assert_eq!(classify_antigravity(&working), AntigravityState::Working);
        let idle = shown(&[RULE, ">", RULE, FOOTER]);
        assert_eq!(classify_antigravity(&idle), AntigravityState::EmptyInputBox);
        let draft = shown(&[RULE, "> fix the build", RULE, FOOTER]);
        assert_eq!(classify_antigravity(&draft), AntigravityState::Unknown);
    }

    #[test]
    fn antigravity_wording_without_its_layout_is_unknown() {
        // What the earlier tests expected a state from.
        for bare in [
            "Workspace Trust\r\nDo you trust this workspace?\r\n[Trust] [Don't Trust]",
            "Command Approval\r\nRun command? `cargo test`\r\n[Approve] [Always allow] [Deny]",
            "⠹ Generating… (Esc to cancel)",
            "│ > │",
        ] {
            let s = feed_screen(10, 60, bare);
            assert_eq!(
                classify_antigravity(&s),
                AntigravityState::Unknown,
                "{bare}"
            );
        }
    }

    #[test]
    fn unified_classify_dispatches_correctly() {
        let rows = [
            "■ You’ve hit your usage limit",
            "",
            "› Ask Codex to do anything",
            "",
            "  GPT-6.2-Astra high · ~/work",
        ];
        let s = shown(&rows);
        assert_eq!(
            classify(ProviderKind::Codex, &s),
            ScreenClassification::Codex(CodexState::UsageLimitRefusal)
        );
        // The same rows are not another client's screen.
        assert_eq!(
            classify(ProviderKind::ClaudeCode, &s),
            ScreenClassification::ClaudeCode(ClaudeCodeState::Unknown)
        );
        assert_eq!(
            classify(ProviderKind::Antigravity, &s),
            ScreenClassification::Antigravity(AntigravityState::Unknown)
        );
    }

    #[test]
    fn a_screen_between_frames_or_not_redrawn_after_a_resize_is_unknown() {
        let rows = [RULE, "❯ ", RULE, "  ? for shortcuts"];
        let mut s = shown(&rows);
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::EmptyInputBox);
        // Inside a synchronized update the screen is a mix of two frames.
        s.feed(b"\x1b[?2026h\x1b[1;1H");
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::Unknown);
        s.feed(b"\x1b[?2026l");
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::EmptyInputBox);
        // A new width cuts the rows the client drew.
        s.resize(6, 40);
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::Unknown);
        assert_eq!(
            classify_claude_code_lines(&s.visible_lines()),
            ClaudeCodeState::EmptyInputBox,
            "the rows alone still read as a composer"
        );
        s.feed(format!("\x1b[2J\x1b[H{}", rows.join("\r\n")).as_bytes());
        // The rule wraps at 40 columns and is no longer one row: the client would have
        // drawn a shorter one. The screen is read again, as whatever it now shows.
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::Unknown);
        let narrow = [
            "────────────────────",
            "❯ ",
            "────────────────────",
            "  ? for shortcuts",
        ];
        s.feed(format!("\x1b[2J\x1b[H{}", narrow.join("\r\n")).as_bytes());
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::EmptyInputBox);
    }
}
