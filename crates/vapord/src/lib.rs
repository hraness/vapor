//! Pool coordinator library for `vapord`.

pub mod http;
pub mod plugins;
pub mod probe;
pub mod state;

pub use state::DaemonState;
