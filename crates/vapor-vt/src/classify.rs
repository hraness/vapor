use crate::screen::VtScreen;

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

/// Classifies a Claude Code `VtScreen`.
#[must_use]
pub fn classify_claude_code(screen: &VtScreen) -> ClaudeCodeState {
    let lines = screen.visible_lines();
    classify_claude_code_lines(&lines)
}

/// Classifies Claude Code screen lines directly.
#[must_use]
pub fn classify_claude_code_lines(lines: &[String]) -> ClaudeCodeState {
    let norm = normalize_text(lines);
    if norm.is_empty() {
        return ClaudeCodeState::Unknown;
    }

    if norm.contains("do you trust the files in this folder") {
        return ClaudeCodeState::FolderTrustDialog;
    }

    if norm.contains("usage limit")
        || norm.contains("limit reached")
        || norm.contains("hit your limit")
        || norm.contains("rate limit reached")
    {
        return ClaudeCodeState::LimitDialog;
    }

    if norm.contains("waiting for reset")
        || norm.contains("client reset")
        || norm.contains("resets at")
        || norm.contains("resets in")
        || norm.contains("limit resets")
        || norm.contains("will reset")
        || norm.contains("try again at")
        || norm.contains("try again in")
    {
        return ClaudeCodeState::ClientResetWait;
    }

    if has_working_indicator(lines, &norm) {
        return ClaudeCodeState::Working;
    }

    if has_empty_input_box(lines, &["try \""]) {
        return ClaudeCodeState::EmptyInputBox;
    }

    ClaudeCodeState::Unknown
}

/// Classifies a Codex `VtScreen`.
#[must_use]
pub fn classify_codex(screen: &VtScreen) -> CodexState {
    let lines = screen.visible_lines();
    classify_codex_lines(&lines)
}

/// Classifies Codex screen lines directly.
#[must_use]
pub fn classify_codex_lines(lines: &[String]) -> CodexState {
    let norm = normalize_text(lines);
    if norm.is_empty() {
        return CodexState::Unknown;
    }

    let compact = strip_all_whitespace(&norm);
    if norm.contains("■ you've hit your usage limit")
        || norm.contains("you've hit your usage limit")
        || compact.contains("■you'vehityourusagelimit")
    {
        return CodexState::UsageLimitRefusal;
    }

    if has_working_indicator(lines, &norm) {
        return CodexState::Working;
    }

    if has_empty_input_box(lines, &["ask codex", "send a message", "type a message"]) {
        return CodexState::EmptyInputBox;
    }

    CodexState::Unknown
}

/// Classifies an Antigravity (`agy`) `VtScreen`.
#[must_use]
pub fn classify_antigravity(screen: &VtScreen) -> AntigravityState {
    let lines = screen.visible_lines();
    classify_antigravity_lines(&lines)
}

/// Classifies Antigravity (`agy`) screen lines directly.
#[must_use]
pub fn classify_antigravity_lines(lines: &[String]) -> AntigravityState {
    let norm = normalize_text(lines);
    if norm.is_empty() {
        return AntigravityState::Unknown;
    }

    if norm.contains("do you trust this workspace")
        || norm.contains("do you trust the files in this workspace")
        || norm.contains("do you trust the authors")
        || norm.contains("trust this workspace")
        || norm.contains("trust workspace")
        || (norm.contains("workspace trust") && (norm.contains("trust") || norm.contains("allow")))
    {
        return AntigravityState::WorkspaceTrustDialog;
    }

    if norm.contains("approve command")
        || norm.contains("command approval")
        || norm.contains("allow this command")
        || norm.contains("run this command")
        || norm.contains("run command?")
        || norm.contains("approve this command")
        || norm.contains("confirm command")
        || (norm.contains("approve")
            && norm.contains("deny")
            && (norm.contains("command") || norm.contains("always allow") || norm.contains("run")))
    {
        return AntigravityState::CommandApprovalPrompt;
    }

    if has_working_indicator(lines, &norm) {
        return AntigravityState::Working;
    }

    if has_empty_input_box(lines, &["ask anything", "type a message", "enter a prompt"]) {
        return AntigravityState::EmptyInputBox;
    }

    AntigravityState::Unknown
}

/// Collapses all whitespace (including line wraps) into single spaces, normalizes curly
/// apostrophes (`’` / `‘`) to straight `'`, and lowercases the text.
fn normalize_text(lines: &[String]) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    for line in lines {
        for ch in line.chars() {
            let mapped = match ch {
                '\u{2018}' | '\u{2019}' => '\'',
                other => other,
            };
            if mapped.is_whitespace() {
                if !prev_space {
                    out.push(' ');
                    prev_space = true;
                }
            } else {
                for lc in mapped.to_lowercase() {
                    out.push(lc);
                }
                prev_space = false;
            }
        }
        if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn strip_all_whitespace(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn has_working_indicator(lines: &[String], norm: &str) -> bool {
    if norm.contains("esc to interrupt")
        || norm.contains("esc to cancel")
        || norm.contains("ctrl+c to interrupt")
        || norm.contains("ctrl+c to cancel")
        || norm.contains("thinking...")
        || norm.contains("thinking…")
        || norm.contains("working...")
        || norm.contains("working…")
        || norm.contains("running...")
        || norm.contains("running…")
        || norm.contains("generating...")
        || norm.contains("generating…")
        || norm.contains("compacting...")
        || norm.contains("compacting…")
    {
        return true;
    }

    lines.iter().any(|line| {
        line.chars().any(is_braille_spinner)
            || (line.chars().any(is_claude_spinner) && (line.contains('…') || line.contains("...")))
    })
}

const fn is_braille_spinner(ch: char) -> bool {
    matches!(
        ch,
        '⠋' | '⠙' | '⠹' | '⠸' | '⠼' | '⠴' | '⠦' | '⠧' | '⠇' | '⠏'
    )
}

const fn is_claude_spinner(ch: char) -> bool {
    matches!(ch, '✽' | '✻' | '✶' | '✢' | '·')
}

fn has_empty_input_box(lines: &[String], placeholders: &[&str]) -> bool {
    for line in lines.iter().rev() {
        let stripped = strip_box_edges(line);
        if stripped.is_empty() {
            continue;
        }
        if let Some(rest) = strip_prompt_prefix(stripped) {
            let rest = rest.trim();
            if rest.is_empty() {
                return true;
            }
            let lower = rest.to_lowercase();
            if placeholders.iter().any(|p| lower.starts_with(p)) {
                return true;
            }
        }
    }
    false
}

fn strip_box_edges(line: &str) -> &str {
    line.trim()
        .trim_matches(|c| matches!(c, '│' | '┃' | '|'))
        .trim()
}

fn strip_prompt_prefix(s: &str) -> Option<&str> {
    s.strip_prefix('❯')
        .or_else(|| s.strip_prefix('›'))
        .or_else(|| s.strip_prefix('>'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_screen(rows: usize, cols: usize, content: &str) -> VtScreen {
        let mut s = VtScreen::new(rows, cols, 16);
        s.feed(content.as_bytes());
        s
    }

    #[test]
    fn claude_code_classifiers() {
        let s = feed_screen(
            10,
            60,
            "Do you trust the files in this folder?\r\n1. Yes, proceed\r\n2. No, exit",
        );
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::FolderTrustDialog);

        for phrase in [
            "You've reached your usage limit for today.",
            "5-hour limit reached. Upgrade to continue.",
            "You hit your limit — please wait.",
        ] {
            let s = feed_screen(10, 60, phrase);
            assert_eq!(classify_claude_code(&s), ClaudeCodeState::LimitDialog);
        }

        let s = feed_screen(10, 60, "Waiting for reset...\r\nResets at 4:00 PM UTC");
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::ClientResetWait);

        let s = feed_screen(10, 60, "✽ Thinking… (esc to interrupt)\r\n│ ❯ │");
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::Working);

        let s = feed_screen(10, 60, "╭────────────╮\r\n│ ❯          │\r\n╰────────────╯");
        assert_eq!(classify_claude_code(&s), ClaudeCodeState::EmptyInputBox);
    }

    #[test]
    fn codex_classifiers_including_curly_and_wrapped() {
        let s1 = feed_screen(10, 60, "■ You've hit your usage limit. Try again later.");
        assert_eq!(classify_codex(&s1), CodexState::UsageLimitRefusal);

        let s2 = feed_screen(10, 60, "■ You’ve hit your usage limit. Try again later.");
        assert_eq!(classify_codex(&s2), CodexState::UsageLimitRefusal);

        // Narrow terminal forcing line wrap right in the middle of the refusal.
        let s3 = feed_screen(10, 14, "■ You’ve hit your usage limit.");
        assert_eq!(classify_codex(&s3), CodexState::UsageLimitRefusal);

        let s4 = feed_screen(10, 60, "⠋ Working... (esc to interrupt)");
        assert_eq!(classify_codex(&s4), CodexState::Working);

        let s5 = feed_screen(10, 60, "› ");
        assert_eq!(classify_codex(&s5), CodexState::EmptyInputBox);
    }

    #[test]
    fn antigravity_classifiers() {
        let s1 = feed_screen(
            10,
            60,
            "Workspace Trust\r\nDo you trust this workspace?\r\n[Trust] [Don't Trust]",
        );
        assert_eq!(
            classify_antigravity(&s1),
            AntigravityState::WorkspaceTrustDialog
        );

        let s2 = feed_screen(
            10,
            60,
            "Command Approval\r\nRun command? `cargo test`\r\n[Approve] [Always allow] [Deny]",
        );
        assert_eq!(
            classify_antigravity(&s2),
            AntigravityState::CommandApprovalPrompt
        );

        let s3 = feed_screen(10, 60, "⠹ Generating… (Esc to cancel)");
        assert_eq!(classify_antigravity(&s3), AntigravityState::Working);

        let s4 = feed_screen(10, 60, "│ > │");
        assert_eq!(classify_antigravity(&s4), AntigravityState::EmptyInputBox);
    }

    #[test]
    fn unified_classify_dispatches_correctly() {
        let s = feed_screen(6, 40, "■ You’ve hit your usage limit");
        assert_eq!(
            classify(ProviderKind::Codex, &s),
            ScreenClassification::Codex(CodexState::UsageLimitRefusal)
        );
    }
}
