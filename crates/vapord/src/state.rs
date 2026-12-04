//! Shared daemon state, atomic JSON persistence, lease reaper, and reset-hook dispatch.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{Mutex, RwLock, broadcast};
use vapor_core::{PoolLedger, RemoveAccountError, RoutingPolicy};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, ClaimResetResponse,
    ClaimResetStatus, HandoffReceipt, ImportAccountsResponse, Lease, LeaseToken,
    PluginActionRequest, PluginInfo, PoolEvent, PoolSnapshot, ProviderKind,
};

use crate::plugins::{PluginRegistry, default_plugins_dir};

const EVENT_CHANNEL_CAPACITY: usize = 256;
const CODEX_CLAIM_TIMEOUT: Duration = Duration::from_secs(15);
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn default_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn default_plugin_registry() -> Arc<PluginRegistry> {
    let dir = default_plugins_dir(&default_home_dir());
    Arc::new(PluginRegistry::load_from_dir(&dir))
}

/// Error returned by [`DaemonState::remove_account`].
#[derive(Debug)]
pub enum RemoveAccountStateError {
    Ledger(RemoveAccountError),
    Io(io::Error),
}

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
    plugins: Arc<PluginRegistry>,
    home_dir: Option<PathBuf>,
    persist_lock: Arc<Mutex<()>>,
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
                plugins: default_plugin_registry(),
                home_dir: None,
                persist_lock: Arc::new(Mutex::new(())),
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
                plugins: default_plugin_registry(),
                home_dir: None,
                persist_lock: Arc::new(Mutex::new(())),
            }),
        })
    }

    /// Replaces the active `PluginRegistry` on this `DaemonState`.
    pub fn with_plugins(self, plugins: PluginRegistry) -> Self {
        Self {
            inner: Arc::new(DaemonStateInner {
                ledger: Arc::clone(&self.inner.ledger),
                policy: self.inner.policy.clone(),
                events: self.inner.events.clone(),
                state_path: self.inner.state_path.clone(),
                reset_hook: self.inner.reset_hook.clone(),
                plugins: Arc::new(plugins),
                home_dir: self.inner.home_dir.clone(),
                persist_lock: Arc::clone(&self.inner.persist_lock),
            }),
        }
    }

    /// Overrides the home directory used for local account discovery and probing (useful in tests).
    pub fn with_home_dir(self, home_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(DaemonStateInner {
                ledger: Arc::clone(&self.inner.ledger),
                policy: self.inner.policy.clone(),
                events: self.inner.events.clone(),
                state_path: self.inner.state_path.clone(),
                reset_hook: self.inner.reset_hook.clone(),
                plugins: Arc::clone(&self.inner.plugins),
                home_dir: Some(home_dir),
                persist_lock: Arc::clone(&self.inner.persist_lock),
            }),
        }
    }

    fn effective_home_dir(&self) -> PathBuf {
        self.inner.home_dir.clone().unwrap_or_else(default_home_dir)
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

    /// Broadcasts `event` on the live event channel and fans it out to subscribed plugins.
    pub fn emit_event(&self, event: PoolEvent) {
        self.inner.plugins.dispatch_event(&event);
        let _ = self.inner.events.send(event);
    }

    /// Returns the active plugin registry.
    pub fn plugins(&self) -> &Arc<PluginRegistry> {
        &self.inner.plugins
    }

    /// Lists all discovered plugins as public `PluginInfo` summaries.
    pub fn list_plugins(&self) -> Vec<PluginInfo> {
        self.inner.plugins.list_info()
    }

    /// Invokes a named hook plugin once with a sample `PoolEvent::Snapshot` payload.
    pub async fn test_plugin(&self, name: &str) -> Result<String, String> {
        let sample = PoolEvent::Snapshot(self.snapshot().await);
        self.inner.plugins.test_plugin(name, &sample).await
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
        self.emit_event(PoolEvent::AccountUpdated(stored.clone()));

        if stored
            .usage
            .as_ref()
            .is_some_and(|u| u.earned_reset_available)
        {
            self.trigger_reset_hook(stored.id.clone(), stored.provider, None);
        }

        Ok(stored)
    }

    /// Insert-only discovery and import of local accounts under the daemon's home directory.
    ///
    /// Skips any discovered account whose `id` OR `config_dir` is already present in the ledger.
    /// Persists `pool.json`, broadcasts `PoolEvent::AccountUpdated` for each newly imported
    /// account, and triggers a background usage probe if at least one account was imported.
    pub async fn import_local_accounts(&self) -> io::Result<ImportAccountsResponse> {
        let home = self.effective_home_dir();
        self.import_local_accounts_from_home(&home).await
    }

    /// Like [`Self::import_local_accounts`], using an explicit `home_dir`.
    pub async fn import_local_accounts_from_home(
        &self,
        home_dir: &Path,
    ) -> io::Result<ImportAccountsResponse> {
        let home = home_dir.to_path_buf();
        let discovered =
            tokio::task::spawn_blocking(move || vapor_providers::discover_local_accounts(&home))
                .await
                .map_err(io::Error::other)?;

        let (imported, skipped) = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.import_accounts(discovered)
        };

        if !imported.is_empty() {
            self.persist().await?;
            for acc in &imported {
                self.emit_event(PoolEvent::AccountUpdated(acc.clone()));
            }
            if tokio::runtime::Handle::try_current().is_ok() {
                let state = self.clone();
                tokio::spawn(async move {
                    if let Err(err) = state.probe_local_usage().await {
                        eprintln!("vapord: background probe after account import failed: {err}");
                    }
                });
            }
        }

        Ok(ImportAccountsResponse { imported, skipped })
    }

    /// Marks an account as `AccountReadiness::Held { reason }` without clobbering `usage` or
    /// racing with background probes.
    pub async fn hold_account(
        &self,
        account_id: &AccountId,
        reason: String,
    ) -> io::Result<Option<AccountRecord>> {
        let updated = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.set_account_readiness(account_id, AccountReadiness::Held { reason })
        };

        if let Some(ref stored) = updated {
            self.persist().await?;
            self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
        }

        Ok(updated)
    }

    /// Marks an account as `AccountReadiness::Ready` without clobbering `usage` or racing
    /// with background probes.
    pub async fn unhold_account(
        &self,
        account_id: &AccountId,
    ) -> io::Result<Option<AccountRecord>> {
        let updated = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.set_account_readiness(account_id, AccountReadiness::Ready)
        };

        if let Some(ref stored) = updated {
            self.persist().await?;
            self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
        }

        Ok(updated)
    }

    /// Removes an account from the pool ledger (never deleting any profile directory on disk).
    ///
    /// Revokes active leases when `force == true` or returns `Err(RemoveAccountError::ActiveSessions(n))`
    /// if active sessions exist and `force == false`. On success, persists `pool.json`, broadcasts
    /// `PoolEvent::Snapshot`, and returns the number of revoked leases.
    pub async fn remove_account(
        &self,
        account_id: &AccountId,
        force: bool,
    ) -> Result<u32, RemoveAccountStateError> {
        let revoked = {
            let mut ledger = self.inner.ledger.write().await;
            ledger
                .remove_account(account_id, force)
                .map_err(RemoveAccountStateError::Ledger)?
        };

        self.persist().await.map_err(RemoveAccountStateError::Io)?;
        let snapshot = self.snapshot().await;
        self.emit_event(PoolEvent::Snapshot(snapshot));

        Ok(revoked.len() as u32)
    }

    /// Probes local usage for all enrolled accounts, upserts updated usage into the ledger,
    /// persists `pool.json`, broadcasts `PoolEvent::AccountUpdated` and `PoolEvent::UsageObserved`
    /// for each updated account, and returns the updated [`PoolSnapshot`].
    pub async fn probe_local_usage(&self) -> io::Result<PoolSnapshot> {
        let home_dir = self.effective_home_dir();
        self.probe_local_usage_with_home(&home_dir).await
    }

    /// Like [`Self::probe_local_usage`], using an explicit `home_dir`.
    pub async fn probe_local_usage_with_home(&self, home_dir: &Path) -> io::Result<PoolSnapshot> {
        let agy_bin = crate::probe::resolve_agy_bin();
        let claude_bin = crate::probe::resolve_claude_bin();
        let codex_bin = crate::probe::resolve_codex_bin();
        self.probe_local_usage_with_home_and_bins(home_dir, &agy_bin, &claude_bin, &codex_bin)
            .await
    }

    /// Like [`Self::probe_local_usage_with_home`], using explicit CLI binary paths (useful for tests).
    pub(crate) async fn probe_local_usage_with_home_and_bins(
        &self,
        home_dir: &Path,
        agy_bin: &str,
        claude_bin: &str,
        codex_bin: &str,
    ) -> io::Result<PoolSnapshot> {
        let now = Self::now_secs();
        let accounts = {
            let ledger = self.inner.ledger.read().await;
            ledger.snapshot(now).accounts
        };

        let updated = crate::probe::probe_local_usage_with_bins(
            &accounts, home_dir, now, agy_bin, claude_bin, codex_bin,
        )
        .await;
        if !updated.is_empty() {
            let stored_accounts = {
                let mut ledger = self.inner.ledger.write().await;
                let mut stored = Vec::with_capacity(updated.len());
                for account in updated {
                    if let Some(usage) = account.usage
                        && let Some(rec) = ledger.update_account_usage(&account.id, usage)
                    {
                        stored.push(rec);
                    }
                }
                stored
            };

            self.persist().await?;
            for stored in stored_accounts {
                self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
                if let Some(usage) = stored.usage.clone() {
                    self.emit_event(PoolEvent::UsageObserved {
                        account_id: stored.id.clone(),
                        provider: stored.provider,
                        usage,
                    });
                }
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

    /// Attempts to claim an earned reset for `account_id` via native Codex RPC or a
    /// configured capability plugin (`claim_reset:<provider>`).
    pub async fn claim_reset(&self, account_id: &AccountId) -> io::Result<ClaimResetResponse> {
        let account = {
            let ledger = self.inner.ledger.read().await;
            ledger.get_account(account_id).cloned()
        };

        let Some(account) = account else {
            let inferred_provider = if account_id.0.starts_with("codex:") {
                ProviderKind::Codex
            } else if account_id.0.starts_with("antigravity:") {
                ProviderKind::Antigravity
            } else {
                ProviderKind::Claude
            };
            return Ok(ClaimResetResponse {
                account_id: account_id.clone(),
                provider: inferred_provider,
                status: ClaimResetStatus::Unavailable,
                reason: Some(format!("account '{}' not found", account_id.0)),
                claim_url: None,
                source: "none".to_string(),
            });
        };

        if account.provider == ProviderKind::Codex {
            let codex_bin = crate::probe::resolve_codex_bin();
            let config_dir = account.config_dir.as_deref().map(PathBuf::from);
            let state_dir = self
                .inner
                .state_path
                .as_deref()
                .and_then(Path::parent)
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| default_home_dir().join(".config").join("vapor"));
            let journal_path = state_dir.join("codex-resets.json");
            let account_id_str = account.id.0.clone();
            let now = Self::now_secs();

            let outcome = tokio::task::spawn_blocking(move || {
                vapor_providers::codex_rpc::claim_codex_reset_sync(
                    &codex_bin,
                    config_dir.as_deref(),
                    &account_id_str,
                    &journal_path,
                    now,
                    CODEX_CLAIM_TIMEOUT,
                )
            })
            .await
            .map_err(io::Error::other)?;

            match outcome {
                Ok(claim) => {
                    if claim.status == ClaimResetStatus::Restored {
                        let stored = {
                            let mut ledger = self.inner.ledger.write().await;
                            let mut updated = ledger
                                .get_account(&account.id)
                                .cloned()
                                .unwrap_or_else(|| account.clone());
                            if let Some(usage) = claim.updated_usage {
                                updated.usage = Some(usage);
                            }
                            updated.readiness = AccountReadiness::Ready;
                            ledger.upsert_account(updated);
                            ledger
                                .get_account(&account.id)
                                .cloned()
                                .expect("account was just upserted")
                        };

                        self.persist().await?;
                        self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
                        if let Some(usage) = stored.usage.clone() {
                            self.emit_event(PoolEvent::UsageObserved {
                                account_id: stored.id.clone(),
                                provider: stored.provider,
                                usage,
                            });
                        }
                    }

                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: claim.status,
                        reason: claim.reason,
                        claim_url: None,
                        source: "native:codex".to_string(),
                    });
                }
                Err(err) => {
                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: ClaimResetStatus::NotClaimed,
                        reason: Some(err),
                        claim_url: None,
                        source: "native:codex".to_string(),
                    });
                }
            }
        }

        let capability = format!("claim_reset:{}", account.provider.as_str());
        if let Some(manifest) = self.inner.plugins.capability_provider(&capability) {
            let plugin_name = manifest.name.clone();
            let request = PluginActionRequest::ClaimReset {
                idempotency_key: format!("claim-{}-{}", account.id.0, Self::now_secs()),
                account: account.clone(),
                claim_url: None,
            };

            match self
                .inner
                .plugins
                .invoke_action(&capability, &request)
                .await
            {
                Ok((resolved_name, resp)) => {
                    if resp.status == ClaimResetStatus::Submitted {
                        let state = self.clone();
                        tokio::spawn(async move {
                            if let Err(err) = state.probe_local_usage().await {
                                eprintln!(
                                    "vapord: follow-up probe after claim_reset failed: {err}"
                                );
                            }
                        });
                    }
                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: resp.status,
                        reason: resp.reason,
                        claim_url: resp.claim_url,
                        source: format!("plugin:{resolved_name}"),
                    });
                }
                Err(err) => {
                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: ClaimResetStatus::NotClaimed,
                        reason: Some(err),
                        claim_url: None,
                        source: format!("plugin:{plugin_name}"),
                    });
                }
            }
        }

        Ok(ClaimResetResponse {
            account_id: account.id,
            provider: account.provider,
            status: ClaimResetStatus::Unavailable,
            reason: Some(format!(
                "no claim_reset handler configured for provider '{}'",
                account.provider.as_str()
            )),
            claim_url: None,
            source: "none".to_string(),
        })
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
            self.emit_event(PoolEvent::LeaseAcquired(lease.clone()));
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
            self.emit_event(PoolEvent::LeaseReleased {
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
        self.emit_event(PoolEvent::HandoffCommitted(receipt));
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
                self.emit_event(PoolEvent::LeaseReleased {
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

    /// Spawns the background usage prober task that periodically probes local accounts.
    pub fn spawn_prober(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let state = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick at t=0.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(err) = state.probe_local_usage().await {
                    eprintln!("vapord: background usage probe failed: {err}");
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
        self.emit_event(PoolEvent::ResetEligible {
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
