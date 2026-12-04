//! Minimal 2D VT screen, provider limit/readiness classifiers, and OSC 7501 emitter.

pub mod classify;
pub mod osc7501;
pub mod screen;

pub use classify::{
    AntigravityState, ClaudeCodeState, CodexState, ProviderKind, ScreenClassification, classify,
    classify_antigravity, classify_antigravity_lines, classify_claude_code,
    classify_claude_code_lines, classify_codex, classify_codex_lines,
};
pub use osc7501::{ProgramStatus, encode_osc_7501, sanitize_osc_message};
pub use screen::VtScreen;
