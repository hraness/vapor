//! Pool coordinator library for `vapord`.

pub mod http;
pub mod plugins;
pub mod probe;
pub mod relay;
pub mod rex_client;
pub mod state;
pub mod tasks;

pub use rex_client::{CliRexClient, RexClient, RexSpawnResult};
pub use state::DaemonState;
pub use tasks::TaskStore;
