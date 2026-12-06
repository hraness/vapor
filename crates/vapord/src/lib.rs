//! Pool coordinator library for `vapord`.

mod blocking;
pub mod http;
pub mod plugin_host;
pub mod plugins;
pub mod probe;
pub mod registry;
pub mod relay;
pub mod rex_client;
pub mod state;
pub mod sync;
pub mod tasks;
mod workspace_http;
#[cfg(target_os = "macos")]
pub use workspace_http::index_local_embeddings;

pub use rex_client::{CliRexClient, RexClient, RexSpawnResult};
pub use state::DaemonState;
pub use tasks::TaskStore;

/// Spawn long-lived daemon services with one Tokio task representation per output type.
pub fn spawn_background<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    spawn_boxed(Box::pin(future))
}

#[inline(never)]
fn spawn_boxed<T: Send + 'static>(
    future: std::pin::Pin<Box<dyn Future<Output = T> + Send>>,
) -> tokio::task::JoinHandle<T> {
    tokio::spawn(future)
}
