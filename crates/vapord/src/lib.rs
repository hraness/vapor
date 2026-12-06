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

/// Runs a daemon background job, sharing Tokio's allocation and scheduler code
/// across jobs with the same result type. The returned handle retains normal
/// cancellation, panic propagation, and shutdown behavior.
pub fn spawn_background<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let task: std::pin::Pin<Box<dyn Future<Output = T> + Send>> = Box::pin(future);
    tokio::spawn(task)
}
