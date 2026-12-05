//! Minimal 2D VT screen, provider screen classifiers, and the OSC 7501 status protocol codec.

mod antigravity_screen;
pub mod classify;
mod claude_screen;
mod codex_screen;
pub mod folder_question;
pub mod osc7501;
mod rows;
pub mod samples;
pub mod screen;

pub use classify::{
    AntigravityState, ClaudeCodeState, CodexState, ProviderKind, ScreenClassification, classify,
    classify_antigravity, classify_antigravity_lines, classify_claude_code,
    classify_claude_code_lines, classify_codex, classify_codex_lines,
};
pub use folder_question::{
    FolderQuestion, FolderStep, read_folder_question, read_folder_question_lines,
};
pub use osc7501::{
    BlockedKind, CAPABILITY_REPLY, ProgramStatus, StatusFrame, StatusReport, VAPOR_APP_NAME,
    encode_osc_7501, encode_status_report, parse_osc_7501_payload, sanitize_osc_message,
};
pub use screen::VtScreen;
