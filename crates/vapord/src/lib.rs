//! Pool coordinator library for `vapord`.

mod agy_login;
mod blocking;
pub mod http;
pub mod plugin_host;
pub mod plugins;
pub mod probe;
mod qualification;
pub mod registry;
pub mod relay;
pub mod rex_client;
pub mod state;
pub mod sync;
pub mod tasks;
mod trail;
mod workspace_http;
#[cfg(target_os = "macos")]
pub use workspace_http::index_local_embeddings;

pub use rex_client::{CliRexClient, RexClient, RexSpawnResult};
pub use state::DaemonState;
pub use tasks::TaskStore;
