//! Shared daemon state, atomic JSON persistence, lease reaper, and reset-hook dispatch.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex, RwLock, broadcast};
use vapor_core::{PoolLedger, RoutingPolicy};
use vapor_proto::{
    AccountId, AccountRecord, AcquireLeaseRequest, HandoffReceipt, Lease, LeaseToken, PoolEvent,
    PoolSnapshot, ProviderKind,
};

const EVENT_CHANNEL_CAPACITY: usize = 256;
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Thread-safe, cheaply cloneable coordinator state shared across HTTP/WS handlers and background tasks.
#[derive(Clone)]
pub struct DaemonState {
    inner: Arc<DaemonStateInner>,
}

struct DaemonStateInner {
    ledger: Arc<RwLock<PoolLedger>>,
    policy: RoutingPolicy,
    events: broadcast::Sender<PoolEvent>,
    state_path: Option<PathBuf>,
    reset_hook: Option<String>,
    persist_lock: Mutex<()>,
}

impl DaemonState {
    /// Creates a new in-memory `DaemonState` with an empty `PoolLedger`.
    pub fn new(
        policy: RoutingPolicy,
        state_path: Option<PathBuf>,
        reset_hook: Option<String>,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            inner: Arc::new(DaemonStateInner {
                ledger: Arc::new(RwLock::new(PoolLedger::new())),
                policy,
                events,
                state_path,
                reset_hook,
                persist_lock: Mutex::new(()),
            }),
        }
    }

    /// Loads persisted account state from `state_path` if present, or starts with an empty ledger.
    pub fn load_or_new(
        policy: RoutingPolicy,
        state_path: Option<PathBuf>,
        reset_hook: Option<String>,
    ) -> io::Result<Self> {
        let mut ledger = PoolLedger::new();
        if let Some(ref path) = state_path {
            match load_snapshot(path) {
                Ok(snapshot) => {
                    for account in snapshot.accounts {
                        ledger.upsert_account(account);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }

        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Ok(Self {
            inner: Arc::new(DaemonStateInner {
                ledger: Arc::new(RwLock::new(ledger)),
                policy,
                events,
                state_path,
                reset_hook,
                persist_lock: Mutex::new(()),
            }),
        })
    }

    /// Current Unix timestamp in seconds.
    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Returns the underlying ledger lock.
    pub fn ledger(&self) -> &Arc<RwLock<PoolLedger>> {
        &self.inner.ledger
    }

    /// Returns the active routing policy.
    pub fn policy(&self) -> &RoutingPolicy {
        &self.inner.policy
    }

    /// Returns the broadcast sender for `PoolEvent` push notifications.
    pub fn event_tx(&self) -> &broadcast::Sender<PoolEvent> {
        &self.inner.events
    }

    /// Subscribes to live `PoolEvent` broadcasts.
    pub fn subscribe(&self) -> broadcast::Receiver<PoolEvent> {
        self.inner.events.subscribe()
    }

    /// Returns the configured persistence file path, if any.
    pub fn state_path(&self) -> Option<&Path> {
        self.inner.state_path.as_deref()
    }

    /// Returns the configured reset-hook shell command, if any.
    pub fn reset_hook(&self) -> Option<&str> {
        self.inner.reset_hook.as_deref()
    }

    /// Captures a point-in-time `PoolSnapshot`.
    pub async fn snapshot(&self) -> PoolSnapshot {
        let ledger = self.inner.ledger.read().await;
        ledger.snapshot(Self::now_secs())
    }

    /// Inserts or updates an account, persists state, and broadcasts `PoolEvent::AccountUpdated`.
    ///
    /// If `earned_reset_available` is true on the account's usage snapshot, also triggers
    /// `trigger_reset_hook` (broadcasting `PoolEvent::ResetEligible` and spawning the hook if set).
    pub async fn upsert_account(&self, account: AccountRecord) -> io::Result<AccountRecord> {
        let account_id = account.id.clone();
        let stored = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.upsert_account(account);
            ledger
                .get_account(&account_id)
                .cloned()
                .expect("account was just upserted")
        };

        self.persist().await?;
        let _ = self
            .inner
            .events
            .send(PoolEvent::AccountUpdated(stored.clone()));

        if stored
            .usage
            .as_ref()
            .is_some_and(|u| u.earned_reset_available)
        {
            self.trigger_reset_hook(stored.id.clone(), stored.provider, None);
        }

        Ok(stored)
    }

    /// Probes local usage for all enrolled accounts, upserts updated usage into the ledger,
    /// persists `pool.json`, broadcasts `PoolEvent::AccountUpdated` for each updated account,
    /// and returns the updated [`PoolSnapshot`].
    pub async fn probe_local_usage(&self) -> io::Result<PoolSnapshot> {
        let home_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        self.probe_local_usage_with_home(&home_dir).await
    }

    /// Like [`Self::probe_local_usage`], using an explicit `home_dir`.
    pub async fn probe_local_usage_with_home(&self, home_dir: &Path) -> io::Result<PoolSnapshot> {
        let now = Self::now_secs();
        let accounts = {
            let ledger = self.inner.ledger.read().await;
            ledger.snapshot(now).accounts
        };

        let updated = crate::probe::probe_local_usage(&accounts, home_dir, now).await;
        if !updated.is_empty() {
            let stored_accounts = {
                let mut ledger = self.inner.ledger.write().await;
                let mut stored = Vec::with_capacity(updated.len());
                for account in updated {
                    let account_id = account.id.clone();
                    ledger.upsert_account(account);
                    if let Some(rec) = ledger.get_account(&account_id) {
                        stored.push(rec.clone());
                    }
                }
                stored
            };

            self.persist().await?;
            for stored in stored_accounts {
                let _ = self
                    .inner
                    .events
                    .send(PoolEvent::AccountUpdated(stored.clone()));
                if stored
                    .usage
                    .as_ref()
                    .is_some_and(|u| u.earned_reset_available)
                {
                    self.trigger_reset_hook(stored.id.clone(), stored.provider, None);
                }
            }
        }

        Ok(self.snapshot().await)
    }

    /// Attempts to acquire a lease matching `req`, persisting and broadcasting on success.
    pub async fn acquire_lease(&self, req: AcquireLeaseRequest) -> io::Result<Option<Lease>> {
        let now = Self::now_secs();
        let lease = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.acquire(&req, now, &self.inner.policy)
        };

        if let Some(ref lease) = lease {
            self.persist().await?;
            let _ = self
                .inner
                .events
                .send(PoolEvent::LeaseAcquired(lease.clone()));
        }

        Ok(lease)
    }

    /// Renews a live, non-expired lease until `now + ttl_secs`.
    pub async fn renew_lease(&self, token: LeaseToken, ttl_secs: u64) -> io::Result<bool> {
        let now = Self::now_secs();
        let renewed = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.renew(token, now, ttl_secs)
        };

        if renewed {
            self.persist().await?;
        }

        Ok(renewed)
    }

    /// Releases a live lease by fencing token, persisting and broadcasting on success.
    pub async fn release_lease(&self, token: LeaseToken) -> io::Result<bool> {
        let released = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.release(token)
        };

        if let Some(lease) = released {
            self.persist().await?;
            let _ = self.inner.events.send(PoolEvent::LeaseReleased {
                token: lease.token,
                session_id: lease.session_id,
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Records and broadcasts a committed handoff receipt.
    pub fn commit_handoff(&self, receipt: HandoffReceipt) {
        let _ = self.inner.events.send(PoolEvent::HandoffCommitted(receipt));
    }

    /// Expires all leases whose `expires_at_secs <= now_secs`, persisting and broadcasting
    /// `PoolEvent::LeaseReleased` for each expired lease.
    pub async fn reap_expired(&self) -> io::Result<Vec<Lease>> {
        let now = Self::now_secs();
        let expired = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.expire_stale(now)
        };

        if !expired.is_empty() {
            self.persist().await?;
            for lease in &expired {
                let _ = self.inner.events.send(PoolEvent::LeaseReleased {
                    token: lease.token,
                    session_id: lease.session_id.clone(),
                });
            }
        }

        Ok(expired)
    }

    /// Spawns the background lease reaper task that periodically expires stale leases.
    pub fn spawn_reaper(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let state = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick at t=0.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(err) = state.reap_expired().await {
                    eprintln!("vapord: failed to persist after reaping expired leases: {err}");
                }
            }
        })
    }

    /// Broadcasts `PoolEvent::ResetEligible` and, if `reset_hook` is configured, spawns it
    /// asynchronously with `VAPOR_ACCOUNT_ID`, `VAPOR_PROVIDER`, and `VAPOR_CLAIM_URL`.
    pub fn trigger_reset_hook(
        &self,
        account_id: AccountId,
        provider: ProviderKind,
        claim_url: Option<String>,
    ) {
        let _ = self.inner.events.send(PoolEvent::ResetEligible {
            account_id: account_id.clone(),
            provider,
            claim_url: claim_url.clone(),
        });

        let Some(cmd) = self.inner.reset_hook.clone() else {
            return;
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        handle.spawn(async move {
            #[cfg(unix)]
            let mut command = {
                let mut c = tokio::process::Command::new("sh");
                c.arg("-c").arg(&cmd);
                c
            };
            #[cfg(not(unix))]
            let mut command = {
                let mut c = tokio::process::Command::new("cmd");
                c.arg("/C").arg(&cmd);
                c
            };

            command
                .env("VAPOR_ACCOUNT_ID", &account_id.0)
                .env("VAPOR_PROVIDER", provider.as_str())
                .env("VAPOR_CLAIM_URL", claim_url.as_deref().unwrap_or(""));

            match command.status().await {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    eprintln!(
                        "vapord: reset hook exited with {status} for account {}",
                        account_id.0
                    );
                }
                Err(err) => {
                    eprintln!(
                        "vapord: failed to execute reset hook for account {}: {err}",
                        account_id.0
                    );
                }
            }
        });
    }

    /// Atomically persists the current `PoolSnapshot` to `state_path` via temp-file + rename.
    pub async fn persist(&self) -> io::Result<()> {
        let Some(path) = self.inner.state_path.clone() else {
            return Ok(());
        };
        let _guard = self.inner.persist_lock.lock().await;
        let snapshot = self.snapshot().await;
        tokio::task::spawn_blocking(move || save_snapshot_atomic(&path, &snapshot))
            .await
            .map_err(io::Error::other)?
    }
}

/// Loads a `PoolSnapshot` from a JSON file on disk.
pub fn load_snapshot(path: &Path) -> io::Result<PoolSnapshot> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Writes `snapshot` as pretty JSON to a temporary file in the same directory and atomically renames it.
pub fn save_snapshot_atomic(path: &Path, snapshot: &PoolSnapshot) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let payload = serde_json::to_vec_pretty(snapshot)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("pool.json");
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> io::Result<()> {
        let mut file = std::fs::File::create(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}
