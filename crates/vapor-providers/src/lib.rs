//! Provider adapters for Claude Code, Codex, and Antigravity (`agy`).

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod import;
pub mod stage;

pub use antigravity::AntigravityAdapter;
pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub use import::discover_legacy_accounts;

use vapor_core::ProviderAdapter;
use vapor_proto::ProviderKind;

/// Construct the default adapter for a given provider kind.
pub fn adapter_for(kind: ProviderKind) -> Box<dyn ProviderAdapter> {
    match kind {
        ProviderKind::Claude => Box::new(ClaudeAdapter::new()),
        ProviderKind::Codex => Box::new(CodexAdapter::new()),
        ProviderKind::Antigravity => Box::new(AntigravityAdapter::new()),
    }
}
