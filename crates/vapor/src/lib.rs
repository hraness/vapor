//! CLI and in-place PTY swap wrapper for `vapor`.

pub mod autopilot;
pub mod client;
pub mod cloud;
pub mod daemon;
pub mod doctor;
pub mod host_tty;
mod media;
pub mod plugin_scaffold;
pub mod rex;
pub mod surface_session;
pub mod swap;
pub mod title;
pub mod trail;

pub use client::{DaemonEndpoint, LocalPoolStore, VaporClient};
pub use doctor::{DoctorReport, collect_doctor_report, format_doctor_report};
pub use rex::{RexEnv, find_rex_binary, is_inside_rex, open_url_via_rex, rex_status_summary};
pub use swap::{PtySessionRunner, RunnerConfig, SessionOutcome};

#[cfg(unix)]
pub mod managed_foreground;
