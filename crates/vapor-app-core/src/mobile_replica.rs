//! A paired client's account-scoped, offline SQLite replica. The relay owns device authentication.
use crate::bindings::SurfaceError;
use std::path::Path;
use std::sync::Arc;
use vapor_store::VaporStore;

fn invalid(message: impl Into<String>) -> SurfaceError {
    SurfaceError::Invalid {
        message: message.into(),
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(uniffi::Record)]
pub struct ReplicaStatus {
    pub last_sync_secs: u64,
    pub pending: u64,
}

#[derive(uniffi::Object)]
pub struct SurfaceReplica {
    db: VaporStore,
    #[cfg(any(test, feature = "native-session"))]
    syncing: std::sync::atomic::AtomicBool,
}

#[uniffi::export]
impl SurfaceReplica {
    /// Use a path scoped to the paired credential, separate from device-local plugin approvals.
    #[uniffi::constructor]
    pub fn open(device_id: String, path: String) -> Result<Arc<Self>, SurfaceError> {
        if device_id.is_empty() || device_id.len() > 256 || !Path::new(&path).is_absolute() {
            return Err(invalid(
                "Expected a scoped replica path and device identity",
            ));
        }
        Ok(Arc::new(Self {
            #[cfg(any(test, feature = "native-session"))]
            syncing: false.into(),
            db: VaporStore::open(Path::new(&path), &device_id).map_err(invalid)?,
        }))
    }

    pub fn status(&self) -> Result<ReplicaStatus, SurfaceError> {
        let (last_sync_secs, pending) = self.db.paired_replica_status().map_err(invalid)?;
        Ok(ReplicaStatus {
            last_sync_secs,
            pending: pending as u64,
        })
    }

    pub fn forum(&self, project: String) -> Result<String, SurfaceError> {
        self.confirmed()?;
        if project.len() > 2048 {
            return Err(invalid("Project name is too long"));
        }
        serde_json::to_string(&self.db.forum_snapshot(&project).map_err(invalid)?)
            .map_err(|e| invalid(e.to_string()))
    }

    pub fn post(
        &self,
        project: String,
        thread: Option<String>,
        title: String,
        body: String,
    ) -> Result<String, SurfaceError> {
        self.confirmed()?;
        if body.trim().is_empty()
            || body.len() > 65536
            || project.len() > 2048
            || title.len() > 1024
            || thread
                .as_ref()
                .is_some_and(|id| id.is_empty() || id.len() > 2048)
        {
            return Err(invalid("Invalid Forum post"));
        }
        let (_, post) = self
            .db
            .forum_post(
                &project,
                thread.as_deref(),
                &title,
                "owner",
                &body,
                now_secs(),
            )
            .map_err(invalid)?;
        Ok(post.id)
    }

    pub fn answer(&self, id: String, text: String, keep: bool) -> Result<(), SurfaceError> {
        self.confirmed()?;
        if id.is_empty() || id.len() > 2048 || text.trim().is_empty() || text.len() > 65536 {
            return Err(invalid("Invalid Forum answer"));
        }
        self.db
            .forum_answer_question(&id, "owner", &text, keep, now_secs())
            .map_err(invalid)?;
        Ok(())
    }

    /// Only explicitly host-stamped replicated rows are eligible on a paired client.
    pub fn history(
        &self,
        host: String,
        query: String,
        before_time: Option<String>,
        before_id: Option<String>,
        limit: u32,
    ) -> Result<String, SurfaceError> {
        self.confirmed()?;
        if host.is_empty()
            || host.len() > 256
            || host.chars().any(char::is_control)
            || query.len() > 256
        {
            return Err(invalid("Invalid host or history query"));
        }
        let before = match (before_time, before_id) {
            (None, None) => None,
            (Some(at), Some(id))
                if at
                    .parse::<i64>()
                    .is_ok_and(|v| v >= 0 && at == v.to_string())
                    && !id.is_empty()
                    && id.len() <= 2048
                    && !id.chars().any(char::is_control) =>
            {
                Some(vapor_store::HistoryCursor {
                    updated_at_secs: at,
                    id,
                })
            }
            _ => return Err(invalid("Invalid history cursor")),
        };
        let terms: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        let page = self
            .db
            .task_history(
                &host,
                false,
                before.as_ref(),
                limit as usize,
                &terms,
                |row| crate::presenter::matches_query(row, &terms),
            )
            .map_err(invalid)?;
        serde_json::to_string(&page).map_err(|e| invalid(e.to_string()))
    }

    pub fn facet(
        &self,
        kind: String,
        id: String,
        namespace: String,
    ) -> Result<Option<String>, SurfaceError> {
        self.confirmed()?;
        self.db
            .record_facet(&kind, &id, &namespace)
            .map_err(invalid)?
            .map(|value| serde_json::to_string(&value))
            .transpose()
            .map_err(|e| invalid(e.to_string()))
    }

    pub fn suspend_access(&self) -> Result<(), SurfaceError> {
        self.db.suspend_paired_sync().map_err(invalid)
    }

    pub fn icon(&self, sha256: String) -> Result<Option<Vec<u8>>, SurfaceError> {
        self.confirmed()?;
        if sha256.len() != 64 || !sha256.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(invalid("Invalid icon digest"));
        }
        let blob = self.db.get_blob(&sha256).map_err(invalid)?;
        Ok(blob
            .filter(|b| b.mime == "image/png" && b.bytes <= 128 * 1024)
            .map(|b| b.data))
    }
}

impl SurfaceReplica {
    fn confirmed(&self) -> Result<(), SurfaceError> {
        if self.status()?.last_sync_secs == 0 {
            return Err(invalid("Connect once to open the paired workspace."));
        }
        Ok(())
    }
}

#[derive(uniffi::Record)]
pub struct ReplicaSyncResult {
    pub status: u16,
    pub more: bool,
    pub write_error: Option<String>,
}

// An unacknowledged write remains in SQLite even if entitlement is revoked.
#[cfg(any(test, feature = "native-session"))]
impl SurfaceReplica {
    async fn sync_with(
        &self,
        origin: &str,
        client: &impl vapor_store::replication::ReplicaTransport,
    ) -> Result<ReplicaSyncResult, SurfaceError> {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        if self.syncing.swap(true, Ordering::AcqRel) {
            return Ok(ReplicaSyncResult {
                status: 409,
                more: false,
                write_error: None,
            });
        }
        let _reset = Reset(&self.syncing);
        let start = self.db.paired_generation().map_err(invalid)?;
        #[derive(serde::Deserialize)]
        struct Identity {
            device: Id,
            user: Id,
        }
        #[derive(serde::Deserialize)]
        struct Id {
            id: String,
        }
        let raw = client
            .call("GET", "/api/device/current", Vec::new(), "application/json")
            .await
            .map_err(invalid)?;
        let identity: Identity =
            serde_json::from_slice(&raw).map_err(|_| invalid("Invalid paired identity"))?;
        if [&identity.device.id, &identity.user.id]
            .iter()
            .any(|id| id.is_empty() || id.len() > 256)
        {
            return Err(invalid("Invalid paired identity"));
        }
        if let Err(error) = self.db.bind_sync_account(origin, &identity.user.id) {
            self.suspend_access()?;
            return Err(invalid(error));
        }
        // Keep the first activation read-only until the live subscription has admitted a pull.
        let can_send = self.status()?.last_sync_secs != 0;
        let page = vapor_store::replication::exchange(
            client,
            &self.db,
            &identity.device.id,
            true,
            can_send,
        )
        .await
        .map_err(invalid)?;
        if self.db.paired_generation().map_err(invalid)? != start {
            return Err(invalid("Paired access changed during sync"));
        }
        self.db
            .apply_remote_changes(&page.changes, now_secs().saturating_mul(1000))
            .map_err(invalid)?;
        self.db
            .confirm_paired_sync(start, now_secs())
            .map_err(invalid)?;
        let more = page.more
            || (page.write_error.is_none() && self.db.has_sendable_ops().map_err(invalid)?);
        Ok(ReplicaSyncResult {
            status: 200,
            more,
            write_error: page.write_error,
        })
    }
}

#[cfg(feature = "native-session")]
mod network {
    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering};

    struct Paired<'a> {
        endpoint: &'a str,
        bearer: &'a str,
        denied: AtomicU16,
    }
    impl vapor_store::replication::ReplicaTransport for Paired<'_> {
        async fn call(
            &self,
            method: &str,
            path: &str,
            body: Vec<u8>,
            mime: &str,
        ) -> Result<Vec<u8>, String> {
            let limit = if method == "GET" && path.starts_with("/api/relay/v1/blobs/") {
                vapor_store::sync_blobs::MAX_BLOB
            } else if path.starts_with("/api/relay/v1/sync/pull?") {
                1_048_576
            } else {
                65_536
            };
            let response = crate::network_session::paired_request(
                self.endpoint,
                self.bearer,
                method,
                path,
                body,
                mime,
                limit as u32,
            )
            .await
            .map_err(|e| {
                if e.to_string() == "HTTP response exceeds byte limit" {
                    "sync response exceeded limit".to_string()
                } else {
                    e.to_string()
                }
            })?;
            if matches!(response.status, 401..=403) {
                self.denied.store(response.status, Ordering::Relaxed);
            }
            if !(200..300).contains(&response.status) {
                return Err(format!("Relay returned HTTP {}", response.status));
            }
            Ok(response.body)
        }
    }

    #[uniffi::export]
    impl SurfaceReplica {
        /// One bounded push and pull. A returning caller can continue while the server has more pages.
        pub async fn synchronize(
            &self,
            endpoint: String,
            bearer: String,
        ) -> Result<ReplicaSyncResult, SurfaceError> {
            let origin = endpoint
                .trim_end_matches('/')
                .trim_end_matches("/api/relay");
            let client = Paired {
                endpoint: origin,
                bearer: &bearer,
                denied: 0.into(),
            };
            let result = self.sync_with(origin, &client).await;
            let status = client.denied.load(Ordering::Relaxed);
            if status != 0 {
                self.suspend_access()?;
                return Ok(ReplicaSyncResult {
                    status,
                    more: false,
                    write_error: None,
                });
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn offline_edit_survives_reopen_without_changing_operation_identity() {
        let name = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vapor-mobile-{name}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("replica.db").to_str().unwrap().to_owned();
        let replica = SurfaceReplica::open("phone".into(), path.clone()).unwrap();
        assert!(
            replica
                .post("p".into(), None, "Discussion".into(), "first".into())
                .is_err()
        );
        replica
            .db
            .bind_sync_account("https://vapor.town", "owner")
            .unwrap();
        replica.db.confirm_paired_sync(0, 1).unwrap();
        let id = replica
            .post("p".into(), None, "Discussion".into(), "first".into())
            .unwrap();
        let first = replica.db.pending_outbox_ops(40).unwrap();
        assert_eq!(first.len(), 2);
        drop(replica);
        let reopened = SurfaceReplica::open("phone".into(), path.clone()).unwrap();
        assert_eq!(first, reopened.db.pending_outbox_ops(40).unwrap());
        let forum: vapor_proto::ForumSnapshot =
            serde_json::from_str(&reopened.forum("p".into()).unwrap()).unwrap();
        assert_eq!(forum.posts[0].id, id);
        assert!(
            reopened
                .db
                .bind_sync_account("https://vapor.town", "other")
                .is_err()
        );
        assert!(
            reopened
                .post(
                    "p".into(),
                    Some("missing".into()),
                    String::new(),
                    "reply".into()
                )
                .is_err()
        );
        assert_eq!(reopened.status().unwrap().pending, 2);
        let other = SurfaceReplica::open("phone".into(), path).unwrap();
        let generation = reopened.db.paired_generation().unwrap();
        other.suspend_access().unwrap();
        assert!(reopened.db.confirm_paired_sync(generation, 2).is_err());
        assert!(reopened.forum("p".into()).is_err());
        assert_eq!(reopened.status().unwrap().pending, 2);
        drop(other);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn lost_commit_ack_retries_the_same_sqlite_mutations_and_keeps_other_accounts_out() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use vapor_store::replication::ReplicaTransport;
        struct Relay {
            account: String,
            lose_ack: AtomicBool,
            sent: Mutex<Vec<Vec<u8>>>,
        }
        impl ReplicaTransport for Relay {
            async fn call(
                &self,
                method: &str,
                path: &str,
                body: Vec<u8>,
                _: &str,
            ) -> Result<Vec<u8>, String> {
                let response = match (method, path) {
                    ("GET", "/api/device/current") => {
                        serde_json::json!({"user":{"id":self.account},"device":{"id":"paired-phone"}})
                    }
                    ("POST", "/api/relay/v1/sync/push") => {
                        self.sent.lock().unwrap().push(body);
                        if self.lose_ack.swap(false, Ordering::Relaxed) {
                            return Err("connection dropped after commit".into());
                        }
                        // The relay has already applied this exact HLC and acknowledges the duplicate.
                        serde_json::json!({"accepted":0,"serverSeq":2})
                    }
                    ("GET", "/api/relay/v1/sync/pull?sinceSeq=0&limit=40") => {
                        serde_json::json!({"changes":[],"watermarkSeq":0,"headSeq":0})
                    }
                    _ => return Err("unexpected route".into()),
                };
                Ok(serde_json::to_vec(&response).unwrap())
            }
        }
        let client = Relay {
            account: "a".into(),
            lose_ack: true.into(),
            sent: Mutex::default(),
        };
        let replica = SurfaceReplica {
            db: VaporStore::open_in_memory("phone").unwrap(),
            syncing: false.into(),
        };
        let origin = "https://vapor.town";
        assert_eq!(
            replica.sync_with(origin, &client).await.unwrap().status,
            200
        );
        let id = replica
            .post("p".into(), None, "new".into(), "keep this".into())
            .unwrap();
        assert!(
            replica
                .sync_with(origin, &client)
                .await
                .unwrap()
                .write_error
                .is_some()
        );
        assert_eq!(replica.status().unwrap().pending, 2);
        assert!(
            replica
                .sync_with(origin, &client)
                .await
                .unwrap()
                .write_error
                .is_none()
        );
        assert_eq!(replica.status().unwrap().pending, 0);
        let sent = client.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0], sent[1]);
        let snapshot: vapor_proto::ForumSnapshot =
            serde_json::from_str(&replica.forum("p".into()).unwrap()).unwrap();
        assert_eq!(snapshot.posts.len(), 1);
        assert_eq!(snapshot.posts[0].id, id);
        let unauthorized = Relay {
            account: "b".into(),
            lose_ack: false.into(),
            sent: Mutex::default(),
        };
        assert!(replica.sync_with(origin, &unauthorized).await.is_err());
        assert!(unauthorized.sent.lock().unwrap().is_empty());
        assert!(replica.forum("p".into()).is_err());
        assert!(
            replica
                .history("host".into(), String::new(), None, None, 10)
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_delayed_pull_cannot_reopen_a_scope_suspended_by_another_handle() {
        use vapor_store::replication::ReplicaTransport;
        struct Slow {
            started: tokio::sync::Notify,
            resume: tokio::sync::Notify,
        }
        impl ReplicaTransport for Slow {
            async fn call(
                &self,
                _: &str,
                path: &str,
                _: Vec<u8>,
                _: &str,
            ) -> Result<Vec<u8>, String> {
                if path == "/api/device/current" {
                    return Ok(br#"{"user":{"id":"owner"},"device":{"id":"phone"}}"#.to_vec());
                }
                assert!(path.starts_with("/api/relay/v1/sync/pull?"));
                self.started.notify_one();
                self.resume.notified().await;
                Ok(br#"{"headSeq":0,"watermarkSeq":0,"changes":[]}"#.to_vec())
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("paired.db").to_str().unwrap().to_owned();
        let running = SurfaceReplica::open("phone".into(), path.clone()).unwrap();
        let second = SurfaceReplica::open("phone".into(), path).unwrap();
        let transport = Arc::new(Slow {
            started: Default::default(),
            resume: Default::default(),
        });
        let job = tokio::spawn({
            let transport = transport.clone();
            async move { running.sync_with("https://vapor.town", &*transport).await }
        });
        transport.started.notified().await;
        second.suspend_access().unwrap();
        transport.resume.notify_one();
        assert!(job.await.unwrap().is_err());
        assert_eq!(second.status().unwrap().last_sync_secs, 0);
    }
}
