//! CLI and in-place PTY swap wrapper for `vapor`.

pub mod client;
pub mod daemon;
pub mod rex;
pub mod swap;

pub use client::{DaemonEndpoint, LocalPoolStore, VaporClient};
pub use rex::{RexEnv, find_rex_binary, is_inside_rex, open_url_via_rex, rex_status_summary};
pub use swap::{PtySessionRunner, RunnerConfig, SessionOutcome};
