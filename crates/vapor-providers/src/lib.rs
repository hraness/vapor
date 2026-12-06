//! Provider adapters for Claude Code, Codex, and Antigravity (`agy`).

pub mod antigravity;
pub mod claude;
pub mod claude_reset;
pub mod claude_usage;
pub mod codex;
pub mod codex_rpc;
pub mod conversation;
pub mod host_identity;
pub mod import;
pub mod interrupted;
pub mod managed_codex;
pub mod native_codex_display;
pub mod onboarding;
pub mod stage;
pub mod trail;

pub use antigravity::AntigravityAdapter;
pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub use import::discover_local_accounts;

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
