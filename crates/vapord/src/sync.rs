//! Coordinate the opt-in account sync process. The daemon owns its in-memory task
//! cache and applies pulled pages under the same lock as local edits.
use crate::{DaemonState, relay::RelayConfig};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use vapor_proto::SyncChange;

#[derive(Serialize, Deserialize)]
pub struct Job {
    pub origin: String,
    pub token: String,
    pub host: String,
    pub path: std::path::PathBuf,
    pub device: Option<String>,
    pub pull: bool,
    pub push: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct Reply {
    pub device: String,
    pub changes: Vec<SyncChange>,
    pub more: bool,
    pub write_error: Option<String>,
}

pub async fn run(
    config: RelayConfig,
    state: DaemonState,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let Some(path) = state.database_path() else {
        return;
    };
    let Ok(db) = state.vapor_store() else { return };
    let mut job = Job {
        origin: config.relay_url,
        token: config.token,
        host: config.host_id,
        path,
        device: None,
        pull: true,
        push: true,
    };
    let mut next_pull = tokio::time::Instant::now();
    let mut next_push = tokio::time::Instant::now();
    let mut write_backoff = Duration::from_millis(1500);
    let mut backoff = Duration::from_millis(1500);
    loop {
        job.pull = tokio::time::Instant::now() >= next_pull;
        job.push = tokio::time::Instant::now() >= next_push;
        let cycle = async {
            if !job.pull && (!job.push || !db.has_sendable_ops()?) {
                return Ok(());
            }
            let input = serde_json::to_string(&job).map_err(|e| e.to_string())?;
            let stdout = crate::plugin_host::run_helper(
                Some("--sync-exchange"),
                &input,
                Duration::from_secs(120),
                crate::plugin_host::local_directory(),
            )
            .await?;
            let parsed: Result<Reply, String> =
                serde_json::from_str(&stdout).map_err(|_| "invalid reply from sync worker")?;
            let reply = parsed?;
            if let Some(error) = reply.write_error {
                eprintln!("vapord sync push: {error}");
                write_backoff = (write_backoff * 2).min(Duration::from_secs(120));
                next_push = tokio::time::Instant::now() + write_backoff;
            } else if job.push {
                write_backoff = Duration::from_millis(1500);
            }
            job.device = Some(reply.device);
            if !reply.changes.is_empty() {
                let state = state.clone();
                let db = db.clone();
                tokio::task::spawn_blocking(move || state.merge_remote_tasks(&db, &reply.changes))
                    .await
                    .map_err(|e| e.to_string())??;
            }
            if job.pull && !reply.more {
                next_pull = tokio::time::Instant::now() + Duration::from_secs(300);
            }
            Ok::<_, String>(())
        };
        tokio::select! {
            _=shutdown.changed()=>return,
            result=cycle=>match result { Ok(())=>backoff=Duration::from_millis(1500),Err(e)=>{eprintln!("vapord sync: {e}");backoff=(backoff*2).min(Duration::from_secs(120));}}
        }
        tokio::select! {_=shutdown.changed()=>return,_=state.sync_wake().notified()=>{next_pull=tokio::time::Instant::now();},_=tokio::time::sleep(backoff)=>{}}
    }
}
