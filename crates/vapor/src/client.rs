//! Zero-dependency HTTP/1.1 client for `vapord` (TCP + Unix domain socket)
//! with optional standalone `LocalPoolStore` fallback (`~/.config/vapor/pool.json`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::net::TcpStream as StdTcpStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use vapor_core::contracts::{PoolTransport, RoutingPolicy};
use vapor_core::lease::{PoolLedger, RemoveAccountError};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, AdoptSessionRequest,
    AttachTaskRequest, ClaimResetResponse, ClaimResetStatus, DispatchRequest, DispatchResponse,
    EmitEventRequest, HandoffReceipt, HealthResponse, HoldAccountRequest, ImportAccountsResponse,
    Lease, LeaseToken, PluginInfo, PoolEvent, PoolSnapshot, ProviderKind, RemoveAccountConflict,
    RemoveAccountResponse, TaskRecord,
};
use vapor_providers::onboarding::{LocalAccountInventory, discover_local_inventory};

#[cfg(unix)]
use std::os::unix::net::UnixStream as StdUnixStream;
#[cfg(unix)]
use tokio::net::UnixStream;

/// Default `vapord` HTTP endpoint when `VAPOR_DAEMON_URL` is unset.
pub const DEFAULT_DAEMON_URL: &str = "http://127.0.0.1:7845";

/// Environment variable overriding the `vapord` URL.
pub const DAEMON_URL_ENV: &str = "VAPOR_DAEMON_URL";

/// Environment variable supplying a Bearer token for local or remote `vapord`.
pub const AUTH_TOKEN_ENV: &str = "VAPOR_AUTH_TOKEN";

/// Environment variable supplying a Vapor Cloud Bearer token.
pub const CLOUD_TOKEN_ENV: &str = "VAPOR_CLOUD_TOKEN";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Parsed daemon transport endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonEndpoint {
    Tcp {
        host: String,
        port: u16,
        base_path: String,
        tls: bool,
    },
    #[cfg(unix)]
    Unix { path: PathBuf, base_path: String },
}

impl DaemonEndpoint {
    /// Parses `http://host:port[/prefix]`, `https://host[:port][/prefix]`,
    /// or `unix:///path/to/vapord.sock`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty daemon URL".to_string());
        }
        if trimmed.chars().any(char::is_control) {
            return Err("daemon URL contains invalid control characters".to_string());
        }

        #[cfg(unix)]
        if let Some(rest) = trimmed
            .strip_prefix("unix://")
            .or_else(|| trimmed.strip_prefix("http+unix://"))
        {
            if rest.is_empty() {
                return Err(format!("missing Unix socket path in `{raw}`"));
            }
            return Ok(Self::Unix {
                path: PathBuf::from(rest),
                base_path: String::new(),
            });
        }

        if trimmed.chars().any(|ch| ch.is_ascii_whitespace()) || trimmed.contains(['\\', '#']) {
            return Err("daemon URL contains invalid whitespace, escape, or fragment".to_string());
        }

        let (tls, default_port, after_scheme) = if let Some(rest) = trimmed.strip_prefix("https://")
        {
            (true, 443u16, rest)
        } else if let Some(rest) = trimmed.strip_prefix("http://") {
            (false, 80u16, rest)
        } else {
            return Err(format!("unsupported daemon URL scheme in `{raw}`"));
        };

        let (authority, base_path) = match after_scheme.find('/') {
            Some(idx) => {
                let path = after_scheme[idx..].trim_end_matches('/').to_string();
                (&after_scheme[..idx], path)
            }
            None => (after_scheme, String::new()),
        };

        if authority.is_empty() {
            return Err(format!("missing host in `{raw}`"));
        }
        if authority.contains(['@', '?']) {
            return Err(
                "daemon URL must not contain user information or an authority query".to_string(),
            );
        }

        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            // IPv6 literal `[::1]:7845`
            let end = rest
                .find(']')
                .ok_or_else(|| format!("invalid IPv6 host in `{raw}`"))?;
            let host = &rest[..end];
            let port_part = &rest[end + 1..];
            let port = if let Some(p) = port_part.strip_prefix(':') {
                p.parse::<u16>()
                    .map_err(|e| format!("invalid port in `{raw}`: {e}"))?
            } else if port_part.is_empty() {
                default_port
            } else {
                return Err(format!("invalid authority in `{raw}`"));
            };
            (host.to_string(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            let port = p
                .parse::<u16>()
                .map_err(|e| format!("invalid port in `{raw}`: {e}"))?;
            (h.to_string(), port)
        } else {
            (authority.to_string(), default_port)
        };

        if host.is_empty() {
            return Err(format!("empty host in `{raw}`"));
        }
        if authority.starts_with('[') {
            host.parse::<std::net::Ipv6Addr>()
                .map_err(|_| "invalid IPv6 daemon host".to_string())?;
        } else if !host
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'-'))
        {
            return Err("invalid daemon host".to_string());
        }

        Ok(Self::Tcp {
            host,
            port,
            base_path,
            tls,
        })
    }

    /// Returns the WebSocket URL for `/v1/events` (`ws://` for HTTP, `wss://` for HTTPS).
    /// Returns `None` for Unix domain sockets.
    pub fn events_ws_url(&self) -> Option<String> {
        match self {
            Self::Tcp {
                host,
                port,
                base_path,
                tls,
            } => {
                let scheme = if *tls { "wss" } else { "ws" };
                let default_port = if *tls { 443 } else { 80 };
                let host_fmt = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.clone()
                };
                let authority = if *port == default_port {
                    host_fmt
                } else {
                    format!("{host_fmt}:{port}")
                };
                Some(format!("{scheme}://{authority}{base_path}/v1/events"))
            }
            #[cfg(unix)]
            Self::Unix { .. } => None,
        }
    }

    /// Returns `true` if this endpoint uses HTTPS/TLS.
    pub fn is_tls(&self) -> bool {
        matches!(self, Self::Tcp { tls: true, .. })
    }

    /// Compares origins without paths; saved cloud credentials never cross origins.
    pub fn same_origin(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Tcp {
                    host: a,
                    port: ap,
                    tls: at,
                    ..
                },
                Self::Tcp {
                    host: b,
                    port: bp,
                    tls: bt,
                    ..
                },
            ) => a.eq_ignore_ascii_case(b) && ap == bp && at == bt,
            #[cfg(unix)]
            (Self::Unix { path: a, .. }, Self::Unix { path: b, .. }) => a == b,
            #[cfg(unix)]
            _ => false,
        }
    }

    fn host_header(&self) -> String {
        match self {
            Self::Tcp {
                host, port, tls, ..
            } => {
                let default_port = if *tls { 443 } else { 80 };
                let host_fmt = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.clone()
                };
                if *port == default_port {
                    host_fmt
                } else {
                    format!("{host_fmt}:{port}")
                }
            }
            #[cfg(unix)]
            Self::Unix { .. } => "localhost".to_string(),
        }
    }

    pub(crate) fn surface_target(&self) -> io::Result<(String, bool)> {
        match self {
            Self::Tcp { tls, base_path, .. } => {
                let scheme = if *tls { "https" } else { "http" };
                Ok((
                    format!("{scheme}://{}{base_path}", self.host_header()),
                    base_path == "/api/relay",
                ))
            }
            #[cfg(unix)]
            Self::Unix { path, .. } => Ok((
                format!(
                    "unix://{}",
                    path.to_str()
                        .ok_or_else(|| io::Error::other("invalid Unix socket path"))?
                ),
                false,
            )),
        }
    }

    fn full_path(&self, path: &str) -> String {
        let base = match self {
            Self::Tcp { base_path, .. } => base_path.as_str(),
            #[cfg(unix)]
            Self::Unix { base_path, .. } => base_path.as_str(),
        };
        if base.is_empty() {
            path.to_string()
        } else {
            format!("{base}{path}")
        }
    }
}

/// On-disk JSON representation for standalone `~/.config/vapor/pool.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct PersistedPool {
    #[serde(default)]
    accounts: Vec<AccountRecord>,
    #[serde(default)]
    policy: RoutingPolicy,
    #[serde(default)]
    handoffs: Vec<HandoffReceipt>,
}

/// Standalone local pool backed by `PoolLedger` and optional JSON file persistence.
#[derive(Debug)]
pub struct LocalPoolStore {
    path: Option<PathBuf>,
    state: Mutex<LocalPoolState>,
}

#[derive(Debug)]
struct LocalPoolState {
    ledger: PoolLedger,
    policy: RoutingPolicy,
    handoffs: Vec<HandoffReceipt>,
}

impl LocalPoolStore {
    /// Creates an in-memory local pool (no disk persistence).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: Mutex::new(LocalPoolState {
                ledger: PoolLedger::new(),
                policy: RoutingPolicy::default(),
                handoffs: Vec::new(),
            }),
        }
    }

    /// Opens or initializes a local pool backed by `path` (e.g. `~/.config/vapor/pool.json`).
    pub fn open(path: PathBuf) -> Result<Self, String> {
        let mut ledger = PoolLedger::new();
        let mut policy = RoutingPolicy::default();
        let mut handoffs = Vec::new();

        if path.exists() {
            let raw = fs::read_to_string(&path)
                .map_err(|e| format!("failed to read local pool `{}`: {e}", path.display()))?;
            if !raw.trim().is_empty() {
                let persisted: PersistedPool = serde_json::from_str(&raw)
                    .map_err(|e| format!("failed to parse local pool `{}`: {e}", path.display()))?;
                for acc in persisted.accounts {
                    ledger.upsert_account(acc);
                }
                policy = persisted.policy;
                handoffs = persisted.handoffs;
            }
        }

        Ok(Self {
            path: Some(path),
            state: Mutex::new(LocalPoolState {
                ledger,
                policy,
                handoffs,
            }),
        })
    }

    /// Returns the default local pool path (`~/.config/vapor/pool.json`).
    pub fn default_path() -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        home.join(".config").join("vapor").join("pool.json")
    }

    /// Returns the configured persistence path, if any.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Inserts or updates an account and persists to disk if a path is configured.
    pub fn upsert_account(&self, account: AccountRecord) -> Result<AccountRecord, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let id = account.id.clone();
        guard.ledger.upsert_account(account);
        let stored = guard
            .ledger
            .get_account(&id)
            .cloned()
            .ok_or_else(|| "upserted account missing from ledger".to_string())?;
        self.persist_locked(&guard)?;
        Ok(stored)
    }

    /// Insert-only import of discovered accounts into the local pool.
    pub fn import_accounts(
        &self,
        discovered: LocalAccountInventory,
    ) -> Result<ImportAccountsResponse, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let applied = discovered.apply(&mut guard.ledger);
        if !applied.changed.is_empty() {
            self.persist_locked(&guard)?;
        }
        Ok(applied.response)
    }

    /// Marks an account as `Held` in the local pool without clobbering `usage`.
    pub fn hold_account(&self, id: &AccountId, reason: String) -> Result<AccountRecord, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let updated = guard
            .ledger
            .set_account_readiness(id, AccountReadiness::Held { reason })
            .ok_or_else(|| format!("account `{}` not found", id.0))?;
        self.persist_locked(&guard)?;
        Ok(updated)
    }

    /// Marks an account as `Ready` in the local pool without clobbering `usage`.
    pub fn unhold_account(&self, id: &AccountId) -> Result<AccountRecord, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let updated = guard
            .ledger
            .set_account_readiness(id, AccountReadiness::Ready)
            .ok_or_else(|| format!("account `{}` not found", id.0))?;
        self.persist_locked(&guard)?;
        Ok(updated)
    }

    /// Removes an account from the local pool (never touching disk profiles).
    pub fn remove_account(
        &self,
        id: &AccountId,
        force: bool,
    ) -> Result<RemoveAccountResponse, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let revoked = guard
            .ledger
            .remove_account(id, force)
            .map_err(|err| match err {
                RemoveAccountError::NotFound => format!("account `{}` not found", id.0),
                RemoveAccountError::ActiveSessions(n) => format!(
                    "account `{}` has {n} active session(s) (pass `--force` to revoke and remove)",
                    id.0
                ),
            })?;
        self.persist_locked(&guard)?;
        Ok(RemoveAccountResponse {
            removed: true,
            revoked_leases: revoked.len() as u32,
        })
    }

    /// Returns a current `PoolSnapshot`.
    pub fn snapshot(&self) -> Result<PoolSnapshot, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let now = now_secs();
        let _ = guard.ledger.expire_stale(now);
        let mut snap = guard.ledger.snapshot(now);
        snap.metadata
            .insert("mode".to_string(), "local".to_string());
        Ok(snap)
    }

    /// Records a committed handoff receipt.
    pub fn record_handoff(&self, receipt: HandoffReceipt) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        guard.handoffs.push(receipt);
        self.persist_locked(&guard)
    }

    /// Returns recorded handoff receipts.
    pub fn handoffs(&self) -> Result<Vec<HandoffReceipt>, String> {
        let guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        Ok(guard.handoffs.clone())
    }

    fn persist_locked(&self, state: &LocalPoolState) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "failed to create local pool dir `{}`: {e}",
                    parent.display()
                )
            })?;
        }
        let persisted = PersistedPool {
            accounts: state.ledger.accounts().cloned().collect(),
            policy: state.policy.clone(),
            handoffs: state.handoffs.clone(),
        };
        let payload = serde_json::to_vec_pretty(&persisted)
            .map_err(|e| format!("failed to serialize local pool: {e}"))?;

        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        fs::write(&tmp, &payload)
            .map_err(|e| format!("failed to write temp pool `{}`: {e}", tmp.display()))?;
        fs::rename(&tmp, path)
            .map_err(|e| format!("failed to rename pool `{}`: {e}", path.display()))?;
        Ok(())
    }
}

impl PoolTransport for LocalPoolStore {
    fn acquire_lease(&self, req: AcquireLeaseRequest) -> Result<Option<Lease>, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let now = now_secs();
        let _ = guard.ledger.expire_stale(now);
        let policy = guard.policy.clone();
        Ok(guard.ledger.acquire(&req, now, &policy))
    }

    fn renew_lease(&self, token: LeaseToken, ttl_secs: u64) -> Result<bool, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let now = now_secs();
        let _ = guard.ledger.expire_stale(now);
        Ok(guard.ledger.renew(token, now, ttl_secs))
    }

    fn release_lease(&self, token: LeaseToken) -> Result<(), String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let _ = guard.ledger.release(token);
        Ok(())
    }

    fn list_accounts(&self) -> Result<Vec<AccountRecord>, String> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| "pool mutex poisoned".to_string())?;
        let now = now_secs();
        let _ = guard.ledger.expire_stale(now);
        Ok(guard.ledger.accounts().cloned().collect())
    }
}

/// Client for `vapord` over HTTP/1.1 (TCP, TLS/HTTPS, or Unix socket) with optional local fallback.
#[derive(Clone)]
pub struct VaporClient {
    endpoint: Option<DaemonEndpoint>,
    fallback: Option<Arc<LocalPoolStore>>,
    bearer_token: Option<String>,
}

impl std::fmt::Debug for VaporClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaporClient")
            .field("endpoint", &self.endpoint)
            .field("fallback", &self.fallback)
            .field(
                "bearer_token",
                &self.bearer_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

#[derive(Debug, Serialize)]
struct RenewLeaseBody {
    token: LeaseToken,
    ttl_secs: u64,
}

#[derive(Debug, Deserialize)]
struct RenewLeaseResponse {
    renewed: bool,
}

#[derive(Debug, Serialize)]
struct ReleaseLeaseBody {
    token: LeaseToken,
}

impl VaporClient {
    /// Creates a client using `VAPOR_DAEMON_URL` (default `http://127.0.0.1:7845`)
    /// with optional Bearer token (`VAPOR_AUTH_TOKEN`, `VAPOR_CLOUD_TOKEN`, or
    /// `~/.config/vapor/cloud.json` for HTTPS endpoints) and fallback to `~/.config/vapor/pool.json`.
    pub fn from_env() -> Result<Self, String> {
        let url = std::env::var(DAEMON_URL_ENV).unwrap_or_else(|_| DEFAULT_DAEMON_URL.to_string());
        let endpoint = DaemonEndpoint::parse(&url)?;
        let bearer_token = resolve_env_bearer_token(&endpoint);
        let fallback = LocalPoolStore::open(LocalPoolStore::default_path())?;
        Ok(Self {
            endpoint: Some(endpoint),
            fallback: Some(Arc::new(fallback)),
            bearer_token,
        })
    }

    /// Creates a client targeting `daemon_url` with an optional local pool fallback.
    pub fn new(daemon_url: &str, fallback: Option<LocalPoolStore>) -> Result<Self, String> {
        let endpoint = DaemonEndpoint::parse(daemon_url)?;
        Ok(Self {
            endpoint: Some(endpoint),
            fallback: fallback.map(Arc::new),
            bearer_token: None,
        })
    }

    /// Creates a standalone client backed solely by a `LocalPoolStore`.
    pub fn standalone(local: LocalPoolStore) -> Self {
        Self {
            endpoint: None,
            fallback: Some(Arc::new(local)),
            bearer_token: None,
        }
    }

    /// Attaches an optional Bearer token sent as `Authorization: Bearer <token>`.
    pub fn with_bearer_token(mut self, token: Option<String>) -> Self {
        self.bearer_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        self
    }

    /// Returns the configured Bearer token, if any.
    pub fn bearer_token(&self) -> Option<&str> {
        self.bearer_token.as_deref()
    }

    /// Returns the configured daemon endpoint, if any.
    pub fn endpoint(&self) -> Option<&DaemonEndpoint> {
        self.endpoint.as_ref()
    }

    pub async fn surface_feed(&self) -> Option<crate::surface_session::SurfaceFeed> {
        crate::surface_session::SurfaceFeed::open(self.endpoint.as_ref()?, self.bearer_token())
            .await
            .ok()
    }

    pub fn allows_standalone_view(&self) -> bool {
        match self.endpoint.as_ref() {
            #[cfg(unix)]
            Some(DaemonEndpoint::Unix { .. }) | None => true,
            #[cfg(not(unix))]
            None => true,
            Some(DaemonEndpoint::Tcp {
                host, base_path, ..
            }) => {
                base_path.is_empty()
                    && (host.eq_ignore_ascii_case("localhost")
                        || host
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback()))
            }
        }
    }

    pub fn standalone_snapshot(&self) -> Option<PoolSnapshot> {
        self.fallback
            .as_ref()
            .and_then(|store| store.snapshot().ok())
    }

    async fn surface_read(
        &self,
        ep: &DaemonEndpoint,
        resource: &str,
    ) -> Result<HttpResponse, crate::surface_session::ReadFailure> {
        if let Some(response) =
            crate::surface_session::fetch(ep, self.bearer_token(), resource).await?
        {
            return Ok(response);
        }
        self.req_async(ep, "GET", &format!("/v1/{resource}"), None)
            .await
            .map_err(crate::surface_session::ReadFailure::Unavailable)
    }

    async fn req_async(
        &self,
        ep: &DaemonEndpoint,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, String> {
        http_request_async_with_auth(
            ep,
            method,
            path,
            body,
            self.bearer_token.as_deref(),
            CONNECT_TIMEOUT,
            IO_TIMEOUT,
        )
        .await
    }

    fn req_sync(
        &self,
        ep: &DaemonEndpoint,
        method: &str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, String> {
        http_request_sync_with_auth(ep, method, path, body, self.bearer_token.as_deref())
    }

    /// Checks whether `vapord` is reachable and healthy (`GET /v1/health`).
    pub async fn health(&self) -> Result<bool, String> {
        Ok(self.health_info().await?.is_some())
    }

    /// Fetches `GET /v1/health` from `vapord`, returning `Ok(None)` if unreachable or non-2xx.
    pub async fn health_info(&self) -> Result<Option<HealthResponse>, String> {
        let Some(ep) = &self.endpoint else {
            return Ok(None);
        };
        match self.req_async(ep, "GET", "/v1/health", None).await {
            Ok(resp) if (200..300).contains(&resp.status) => {
                if let Ok(parsed) = serde_json::from_slice::<HealthResponse>(&resp.body) {
                    Ok(Some(parsed))
                } else {
                    Ok(Some(HealthResponse {
                        status: "ok".to_string(),
                        version: "unknown".to_string(),
                    }))
                }
            }
            Ok(_) | Err(_) => Ok(None),
        }
    }

    /// Fetches the current `PoolSnapshot` (`GET /v1/snapshot`), falling back locally if configured.
    pub async fn snapshot(&self) -> Result<PoolSnapshot, String> {
        if let Some(ep) = &self.endpoint {
            match self.surface_read(ep, "snapshot").await {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid snapshot JSON from vapord: {e}"));
                }
                Ok(resp) => {
                    return Err(format!("vapord /v1/snapshot returned HTTP {}", resp.status));
                }
                Err(crate::surface_session::ReadFailure::Invalid(error)) => return Err(error),
                Err(crate::surface_session::ReadFailure::Unavailable(err)) => {
                    if self.allows_standalone_view()
                        && let Some(fb) = &self.fallback
                    {
                        return fb.snapshot();
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .snapshot()
    }

    /// Triggers an immediate probe on `vapord` (`POST /v1/probe`) and returns the refreshed
    /// `PoolSnapshot`, falling back to `self.snapshot().await` if the daemon is unreachable.
    pub async fn probe(&self) -> Result<PoolSnapshot, String> {
        if let Some(ep) = &self.endpoint {
            match self.req_async(ep, "POST", "/v1/probe", None).await {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    if resp.body.is_empty() {
                        return self.snapshot().await;
                    }
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid probe snapshot JSON from vapord: {e}"));
                }
                Ok(resp) => {
                    return Err(format!("vapord /v1/probe returned HTTP {}", resp.status));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.snapshot();
                    }
                    return Err(err);
                }
            }
        }
        self.snapshot().await
    }

    /// Inserts or updates an account in `vapord` (`POST /v1/accounts`), falling back locally.
    pub async fn upsert_account(&self, account: &AccountRecord) -> Result<AccountRecord, String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(account)
                .map_err(|e| format!("failed to serialize account: {e}"))?;
            match self
                .req_async(ep, "POST", "/v1/accounts", Some(&body))
                .await
            {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    if resp.body.is_empty() {
                        return Ok(account.clone());
                    }
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid account JSON from vapord: {e}"));
                }
                Ok(resp) => {
                    return Err(format!("vapord /v1/accounts returned HTTP {}", resp.status));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.upsert_account(account.clone());
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .upsert_account(account.clone())
    }

    /// Triggers insert-only local account discovery and import (`POST /v1/accounts/import`),
    /// falling back locally if `vapord` is unreachable.
    pub async fn import_accounts(&self) -> Result<ImportAccountsResponse, String> {
        if let Some(ep) = &self.endpoint {
            let result = dispatch_http(
                ep,
                "POST",
                "/v1/accounts/import",
                None,
                self.bearer_token.as_deref(),
                CONNECT_TIMEOUT,
                Duration::from_secs(35),
            )
            .await;
            match result {
                Ok(reply) if (200..300).contains(&reply.status) => {
                    return serde_json::from_slice(&reply.body)
                        .map_err(|e| format!("Invalid import response: {e}"));
                }
                Ok(reply) => {
                    return Err(format!(
                        "vapord /v1/accounts/import returned HTTP {}",
                        reply.status
                    ));
                }
                Err(RequestFailure::Connect(error))
                    if self.allows_standalone_view()
                        && matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        ) => {}
                Err(error) => return Err(error.message()),
            }
        }
        let fb = self
            .fallback
            .as_ref()
            .ok_or_else(|| "No local pool configured".to_owned())?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "HOME environment variable is not set".to_owned())?;
        let existing = fb.snapshot()?.accounts;
        let discovered =
            tokio::task::spawn_blocking(move || discover_local_inventory(&home, &existing))
                .await
                .map_err(|e| e.to_string())?;
        fb.import_accounts(discovered)
    }

    pub async fn qualify_account(
        &self,
        account_id: &AccountId,
    ) -> Result<ImportAccountsResponse, String> {
        let endpoint = self
            .endpoint
            .as_ref()
            .ok_or("Start the local Vapor daemon to verify a work login")?;
        let path = format!(
            "/v1/accounts/{}/qualify",
            encode_path_segment(&account_id.0)
        );
        let response = http_request_async_with_auth(
            endpoint,
            "POST",
            &path,
            Some(b"{}"),
            self.bearer_token.as_deref(),
            CONNECT_TIMEOUT,
            Duration::from_secs(110),
        )
        .await?;
        if response.status != 200 {
            return Err(format!(
                "Account verification returned HTTP {}. Sync the accounts to check the work profile.",
                response.status
            ));
        }
        serde_json::from_slice(&response.body).map_err(|e| e.to_string())
    }

    /// Places an account into `Held` state (`POST /v1/accounts/{id}/hold`), falling back locally.
    pub async fn hold_account(
        &self,
        account_id: &AccountId,
        reason: Option<&str>,
    ) -> Result<AccountRecord, String> {
        let resolved_reason = reason
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .unwrap_or("held by operator")
            .to_string();

        if let Some(ep) = &self.endpoint {
            let path = format!("/v1/accounts/{}/hold", encode_path_segment(&account_id.0));
            let body = serde_json::to_vec(&HoldAccountRequest {
                reason: Some(resolved_reason.clone()),
            })
            .map_err(|e| format!("failed to serialize hold request: {e}"))?;
            match self.req_async(ep, "POST", &path, Some(&body)).await {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid account JSON from vapord: {e}"));
                }
                Ok(resp) if resp.status == 404 => {
                    return Err(format!("account `{}` not found", account_id.0));
                }
                Ok(resp) => {
                    return Err(format!("vapord {path} returned HTTP {}", resp.status));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.hold_account(account_id, resolved_reason);
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .hold_account(account_id, resolved_reason)
    }

    /// Restores an account to `Ready` state (`POST /v1/accounts/{id}/unhold`), falling back locally.
    pub async fn unhold_account(&self, account_id: &AccountId) -> Result<AccountRecord, String> {
        if let Some(ep) = &self.endpoint {
            let path = format!("/v1/accounts/{}/unhold", encode_path_segment(&account_id.0));
            match self.req_async(ep, "POST", &path, None).await {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid account JSON from vapord: {e}"));
                }
                Ok(resp) if resp.status == 404 => {
                    return Err(format!("account `{}` not found", account_id.0));
                }
                Ok(resp) => {
                    return Err(format!("vapord {path} returned HTTP {}", resp.status));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.unhold_account(account_id);
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .unhold_account(account_id)
    }

    /// Removes an account from the pool (`DELETE /v1/accounts/{id}[?force=true]`), falling back locally.
    pub async fn remove_account(
        &self,
        account_id: &AccountId,
        force: bool,
    ) -> Result<RemoveAccountResponse, String> {
        if let Some(ep) = &self.endpoint {
            let base = format!("/v1/accounts/{}", encode_path_segment(&account_id.0));
            let path = if force {
                format!("{base}?force=true")
            } else {
                base
            };
            match self.req_async(ep, "DELETE", &path, None).await {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid remove response JSON from vapord: {e}"));
                }
                Ok(resp) if resp.status == 404 => {
                    return Err(format!("account `{}` not found", account_id.0));
                }
                Ok(resp) if resp.status == 409 => {
                    if let Ok(conflict) =
                        serde_json::from_slice::<RemoveAccountConflict>(&resp.body)
                    {
                        return Err(format!(
                            "account `{}` has {} active session(s) (pass `--force` to revoke and remove)",
                            account_id.0, conflict.active_sessions
                        ));
                    }
                    return Err(format!(
                        "account `{}` has active sessions (pass `--force` to revoke and remove)",
                        account_id.0
                    ));
                }
                Ok(resp) => {
                    return Err(format!("vapord {path} returned HTTP {}", resp.status));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.remove_account(account_id, force);
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .remove_account(account_id, force)
    }

    /// Acquires a lease from `vapord` (`POST /v1/leases/acquire`), falling back locally.
    pub async fn acquire_lease(&self, req: &AcquireLeaseRequest) -> Result<Option<Lease>, String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(req)
                .map_err(|e| format!("failed to serialize acquire request: {e}"))?;
            match self
                .req_async(ep, "POST", "/v1/leases/acquire", Some(&body))
                .await
            {
                Ok(resp) if resp.status == 204 || resp.status == 404 => return Ok(None),
                Ok(resp) if (200..300).contains(&resp.status) => {
                    if resp.body.is_empty() || resp.body.trim_ascii() == b"null" {
                        return Ok(None);
                    }
                    let lease: Option<Lease> = serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid lease JSON from vapord: {e}"))?;
                    return Ok(lease);
                }
                Ok(resp) => {
                    return Err(format!(
                        "vapord /v1/leases/acquire returned HTTP {}",
                        resp.status
                    ));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.acquire_lease(req.clone());
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .acquire_lease(req.clone())
    }

    /// Renews a lease (`POST /v1/leases/renew`), falling back locally.
    pub async fn renew_lease(&self, token: LeaseToken, ttl_secs: u64) -> Result<bool, String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(&RenewLeaseBody { token, ttl_secs })
                .map_err(|e| format!("failed to serialize renew request: {e}"))?;
            match self
                .req_async(ep, "POST", "/v1/leases/renew", Some(&body))
                .await
            {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    if resp.body.is_empty() {
                        return Ok(true);
                    }
                    if let Ok(parsed) = serde_json::from_slice::<RenewLeaseResponse>(&resp.body) {
                        return Ok(parsed.renewed);
                    }
                    serde_json::from_slice::<bool>(&resp.body)
                        .map_err(|e| format!("invalid renew response from vapord: {e}"))
                }
                Ok(resp) if resp.status == 404 || resp.status == 409 => Ok(false),
                Ok(resp) => Err(format!(
                    "vapord /v1/leases/renew returned HTTP {}",
                    resp.status
                )),
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.renew_lease(token, ttl_secs);
                    }
                    Err(err)
                }
            }
        } else {
            self.fallback
                .as_ref()
                .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
                .renew_lease(token, ttl_secs)
        }
    }

    /// Releases a lease (`POST /v1/leases/release`), falling back locally.
    pub async fn release_lease(&self, token: LeaseToken) -> Result<(), String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(&ReleaseLeaseBody { token })
                .map_err(|e| format!("failed to serialize release request: {e}"))?;
            match self
                .req_async(ep, "POST", "/v1/leases/release", Some(&body))
                .await
            {
                Ok(resp) if (200..300).contains(&resp.status) || resp.status == 404 => Ok(()),
                Ok(resp) => Err(format!(
                    "vapord /v1/leases/release returned HTTP {}",
                    resp.status
                )),
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.release_lease(token);
                    }
                    Err(err)
                }
            }
        } else {
            self.fallback
                .as_ref()
                .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
                .release_lease(token)
        }
    }

    /// Records a committed handoff receipt (`POST /v1/handoffs`), falling back locally.
    pub async fn record_handoff(&self, receipt: &HandoffReceipt) -> Result<(), String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(receipt)
                .map_err(|e| format!("failed to serialize handoff receipt: {e}"))?;
            match self
                .req_async(ep, "POST", "/v1/handoffs", Some(&body))
                .await
            {
                Ok(resp) if (200..300).contains(&resp.status) => Ok(()),
                Ok(resp) => Err(format!("vapord /v1/handoffs returned HTTP {}", resp.status)),
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.record_handoff(receipt.clone());
                    }
                    Err(err)
                }
            }
        } else {
            self.fallback
                .as_ref()
                .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
                .record_handoff(receipt.clone())
        }
    }

    /// Requests an earned-reset claim for `account_id` (`POST /v1/accounts/{id}/claim-reset`).
    ///
    /// In standalone mode or when `vapord` is unreachable, returns a `ClaimResetResponse`
    /// with `ClaimResetStatus::Unavailable` and reason `"vapord daemon not reachable"`.
    pub async fn claim_reset(&self, account_id: &AccountId) -> Result<ClaimResetResponse, String> {
        let Some(ep) = &self.endpoint else {
            return Ok(self.unavailable_claim_reset(account_id));
        };
        let path = format!(
            "/v1/accounts/{}/claim-reset",
            encode_path_segment(&account_id.0)
        );
        match self.req_async(ep, "POST", &path, None).await {
            Ok(resp) if (200..300).contains(&resp.status) => serde_json::from_slice(&resp.body)
                .map_err(|e| format!("invalid claim-reset JSON from vapord: {e}")),
            Ok(resp) => Err(format!("vapord {path} returned HTTP {}", resp.status)),
            Err(_) => Ok(self.unavailable_claim_reset(account_id)),
        }
    }

    /// Synchronous wrapper for `claim_reset` (used by blocking PTY loops without a Tokio runtime).
    pub fn claim_reset_sync(&self, account_id: &AccountId) -> Result<ClaimResetResponse, String> {
        let Some(ep) = &self.endpoint else {
            return Ok(self.unavailable_claim_reset(account_id));
        };
        let path = format!(
            "/v1/accounts/{}/claim-reset",
            encode_path_segment(&account_id.0)
        );
        match self.req_sync(ep, "POST", &path, None) {
            Ok(resp) if (200..300).contains(&resp.status) => serde_json::from_slice(&resp.body)
                .map_err(|e| format!("invalid claim-reset JSON from vapord: {e}")),
            Ok(resp) => Err(format!("vapord {path} returned HTTP {}", resp.status)),
            Err(_) => Ok(self.unavailable_claim_reset(account_id)),
        }
    }

    /// Lists discovered lifecycle plugins (`GET /v1/plugins`).
    ///
    /// Returns an empty list if `vapord` is unreachable or not configured.
    pub async fn list_plugins(&self) -> Result<Vec<PluginInfo>, String> {
        let Some(ep) = &self.endpoint else {
            return Ok(Vec::new());
        };
        match self.req_async(ep, "GET", "/v1/plugins", None).await {
            Ok(resp) if (200..300).contains(&resp.status) => parse_plugin_list(&resp.body),
            Ok(resp) => Err(format!("vapord /v1/plugins returned HTTP {}", resp.status)),
            Err(_) => Ok(Vec::new()),
        }
    }

    /// Runs a synthetic test dispatch against a plugin (`POST /v1/plugins/{name}/test`)
    /// and returns the `"output"` field from the JSON response.
    pub async fn test_plugin(&self, name: &str) -> Result<String, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not reachable".to_string())?;
        let path = format!("/v1/plugins/{}/test", encode_path_segment(name));
        let resp = self.req_async(ep, "POST", &path, None).await?;
        if !(200..300).contains(&resp.status) {
            let detail = String::from_utf8_lossy(&resp.body);
            let detail = detail.trim();
            return if detail.is_empty() {
                Err(format!("vapord {path} returned HTTP {}", resp.status))
            } else {
                Err(format!(
                    "vapord {path} returned HTTP {}: {detail}",
                    resp.status
                ))
            };
        }
        let val: serde_json::Value = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid plugin test JSON from vapord: {e}"))?;
        if let Some(output) = val.get("output").and_then(serde_json::Value::as_str) {
            Ok(output.to_string())
        } else {
            serde_json::to_string_pretty(&val)
                .map_err(|e| format!("failed to format plugin test response: {e}"))
        }
    }

    /// Dispatches a prompt to Rex via `vapord` (`POST /v1/dispatch`).
    pub async fn dispatch_task(&self, req: &DispatchRequest) -> Result<DispatchResponse, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_string())?;
        let body = serde_json::to_vec(req)
            .map_err(|e| format!("failed to serialize dispatch request: {e}"))?;
        let resp = self
            .req_async(ep, "POST", "/v1/dispatch", Some(&body))
            .await?;
        if !(200..300).contains(&resp.status) {
            let detail = String::from_utf8_lossy(&resp.body);
            let detail = detail.trim();
            return if detail.is_empty() {
                Err(format!("vapord /v1/dispatch returned HTTP {}", resp.status))
            } else {
                Err(format!(
                    "vapord /v1/dispatch returned HTTP {}: {detail}",
                    resp.status
                ))
            };
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid dispatch JSON from vapord: {e}"))
    }

    /// Lists tracked Rex tasks (`GET /v1/tasks`).
    pub async fn list_tasks(&self) -> Result<Vec<TaskRecord>, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_string())?;
        let resp = self
            .surface_read(ep, "tasks")
            .await
            .map_err(crate::surface_session::ReadFailure::message)?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("vapord /v1/tasks returned HTTP {}", resp.status));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid tasks JSON from vapord: {e}"))
    }

    pub async fn search(
        &self,
        query: &str,
        project: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or("vapord daemon not configured")?;
        let path = format!(
            "/v1/forum/search?q={}&project={}",
            encode_path_segment(query),
            encode_path_segment(project.unwrap_or(""))
        );
        let response = http_request_async_with_auth(
            ep,
            "GET",
            &path,
            None,
            self.bearer_token.as_deref(),
            CONNECT_TIMEOUT,
            Duration::from_secs(65),
        )
        .await?;
        if response.status != 200 {
            return Err(format!("Search returned HTTP {}", response.status));
        }
        serde_json::from_slice(&response.body).map_err(|e| e.to_string())
    }

    pub async fn index_media(
        &self,
        file: &Path,
        project: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or("vapord daemon not configured")?;
        let local = match ep {
            DaemonEndpoint::Tcp {
                host, base_path, ..
            } => {
                base_path.is_empty()
                    && host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|addr| addr.is_loopback())
            }
            #[cfg(unix)]
            DaemonEndpoint::Unix { base_path, .. } => base_path.is_empty(),
        };
        if !local {
            return Err(
                "Media indexing requires a loopback IP or a local Vapor Unix socket".into(),
            );
        }
        let title = file
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("Invalid media filename")?;
        let bytes = crate::media::read_file(file)?;
        let (format, body) = crate::media::payload(&bytes)?;
        let path = format!(
            "/v1/search/media?format={format}&title={}&project={}",
            encode_path_segment(title),
            encode_path_segment(project.unwrap_or(""))
        );
        let response = http_request_async_with_auth(
            ep,
            "POST",
            &path,
            Some(body),
            self.bearer_token.as_deref(),
            CONNECT_TIMEOUT,
            Duration::from_secs(70),
        )
        .await?;
        if response.status != 200 {
            return Err(format!(
                "Local media indexing returned HTTP {}",
                response.status
            ));
        }
        serde_json::from_slice(&response.body).map_err(|e| e.to_string())
    }
    pub async fn registry(
        &self,
        action: &str,
        selector: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or("vapord daemon not configured")?;
        let (verb, path) = match action {
            "list" => ("GET", "/v1/registry"),
            "preview" => ("POST", "/v1/registry/preview"),
            "install" => ("POST", "/v1/registry/install"),
            _ => return Err("Unknown registry action".into()),
        };
        let body = selector
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|e| e.to_string())?;
        let resp = http_request_async_with_auth(
            ep,
            verb,
            path,
            body.as_deref(),
            self.bearer_token.as_deref(),
            CONNECT_TIMEOUT,
            Duration::from_secs(50),
        )
        .await?;
        if resp.status != 200 {
            return Err(format!(
                "Registry HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ));
        }
        serde_json::from_slice(&resp.body).map_err(|e| e.to_string())
    }

    /// Build a native deep link after the selected host confirmed this exact page and owner.
    pub fn native_page_link(
        &self,
        page: &vapor_proto::WorkspacePage,
        host: Option<&str>,
    ) -> Option<String> {
        if !vapor_proto::valid_workspace_page_id(&page.id)
            || page.plugin_id.is_empty()
            || page.plugin_id.len() > 128
            || !page.plugin_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        let ep = self.endpoint.as_ref()?;
        let mut uri = format!(
            "vapor://workspace/page?id={}&plugin_id={}",
            encode_path_segment(&page.id),
            encode_path_segment(&page.plugin_id)
        );
        let local = match ep {
            DaemonEndpoint::Tcp {
                host, base_path, ..
            } => {
                base_path.is_empty()
                    && (host.eq_ignore_ascii_case("localhost")
                        || host
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback()))
            }
            #[cfg(unix)]
            DaemonEndpoint::Unix { base_path, .. } => base_path.is_empty(),
        };
        let authenticated_remote = matches!(ep, DaemonEndpoint::Tcp { tls: true, .. })
            && self
                .bearer_token
                .as_deref()
                .is_some_and(|token| !token.is_empty());
        if host.is_some_and(|id| {
            id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        }) {
            return None;
        }
        if cfg!(target_os = "macos") && local && host.is_none() {
            return Some(uri);
        }
        match host {
            Some(id) if local || authenticated_remote => {
                uri.push_str("&host_id=");
                uri.push_str(&encode_path_segment(id));
            }
            _ => return None,
        }
        Some(uri)
    }

    pub async fn workspace_pages(
        &self,
        host: Option<&str>,
    ) -> Result<Vec<vapor_proto::WorkspacePage>, String> {
        let path = workspace_page_path(None, host)?;
        serde_json::from_slice(&self.workspace_resource(&path).await?).map_err(|e| e.to_string())
    }

    pub async fn workspace_page(
        &self,
        page: &vapor_proto::WorkspacePage,
        host: Option<&str>,
    ) -> Result<vapor_proto::ViewNode, String> {
        let path = workspace_page_path(Some(page), host)?;
        serde_json::from_slice(&self.workspace_resource(&path).await?).map_err(|e| e.to_string())
    }

    pub async fn forum_page(
        &self,
        project: &str,
        thread: Option<&str>,
    ) -> Result<vapor_proto::ViewNode, String> {
        let mut path = format!("/v1/forum?project={}", encode_path_segment(project));
        if let Some(thread) = thread {
            path.push_str("&thread=");
            path.push_str(&encode_path_segment(thread));
        }
        let body = self.workspace_resource(&path).await?;
        serde_json::from_slice(&body).map_err(|err| format!("Invalid Forum page: {err}"))
    }

    pub async fn session_slots(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, BTreeMap<String, vapor_proto::ViewNode>>, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or("vapord daemon not configured")?;
        let body = serde_json::to_vec(
            &serde_json::json!({"ids":ids,"slots":vapor_proto::UiSlotId::SESSION_SLOTS}),
        )
        .map_err(|e| e.to_string())?;
        let resp = self
            .req_async(ep, "POST", "/v1/ui/session-slots", Some(&body))
            .await?;
        if resp.status != 200 {
            return Err(format!("Session visuals returned HTTP {}", resp.status));
        }
        serde_json::from_slice(&resp.body).map_err(|e| e.to_string())
    }

    pub async fn session_icon(&self, sha: &str) -> Result<Vec<u8>, String> {
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("Invalid icon digest".into());
        }
        self.workspace_resource(&format!("/v1/blobs/{sha}")).await
    }

    pub async fn trail_advice(
        &self,
        provider: ProviderKind,
        fuel: f64,
        model: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let mut path = format!(
            "/v1/trail/advice?provider={}&fuel={fuel}",
            provider.as_str()
        );
        if let Some(model) = model {
            path.push_str("&model=");
            path.push_str(&encode_path_segment(model));
        }
        serde_json::from_slice(&self.workspace_resource(&path).await?).map_err(|e| e.to_string())
    }

    async fn workspace_resource(&self, path: &str) -> Result<Vec<u8>, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_owned())?;
        let resp = self.req_async(ep, "GET", path, None).await?;
        if resp.status != 200 {
            return Err(format!("vapord returned HTTP {}", resp.status));
        }
        Ok(resp.body)
    }

    /// Fetches a single tracked task by ID (`GET /v1/tasks/{id}`).
    pub async fn get_task(&self, id: &str) -> Result<TaskRecord, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_string())?;
        let path = format!("/v1/tasks/{}", encode_path_segment(id));
        let resp = self.req_async(ep, "GET", &path, None).await?;
        if resp.status == 404 {
            return Err(format!("task `{id}` not found"));
        }
        if !(200..300).contains(&resp.status) {
            return Err(format!("vapord {path} returned HTTP {}", resp.status));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid task JSON from vapord: {e}"))
    }

    /// Pins `title` as a task's name, or with `None` returns it to its automatic name
    /// (`POST /v1/tasks/{id}/rename`).
    pub async fn rename_task(&self, id: &str, title: Option<&str>) -> Result<TaskRecord, String> {
        self.rename_task_on_host(id, title, None).await
    }

    pub async fn rename_task_on_host(
        &self,
        id: &str,
        title: Option<&str>,
        host: Option<&str>,
    ) -> Result<TaskRecord, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_string())?;
        let mut path = format!("/v1/tasks/{}/rename", encode_path_segment(id));
        if let Some(host) = host.filter(
            |_| matches!(ep, DaemonEndpoint::Tcp { base_path, .. } if base_path == "/api/relay"),
        ) {
            if host.is_empty() || host.len() > 256 || host.chars().any(char::is_control) {
                return Err("Invalid host ID".into());
            }
            path.push_str("?host_id=");
            path.push_str(&encode_path_segment(host));
        }
        let body = serde_json::to_vec(&vapor_proto::RenameTaskRequest {
            title: title.map(ToString::to_string),
        })
        .map_err(|e| format!("failed to serialize rename request: {e}"))?;
        let resp = self.req_async(ep, "POST", &path, Some(&body)).await?;
        if resp.status == 404 {
            return Err(format!("task `{id}` not found"));
        }
        if resp.status == 409 {
            return Err("More than one host advertises this task. Set VAPOR_HOST_ID and run vapor tasks rename.".into());
        }
        if !(200..300).contains(&resp.status) {
            return Err(format!("vapord {path} returned HTTP {}", resp.status));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid task JSON from vapord: {e}"))
    }

    /// Asks the daemon to scan its plugins folder again (`POST /v1/plugins/reload`) and
    /// returns the plugins it then has.
    pub async fn reload_plugins(&self) -> Result<Vec<PluginInfo>, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not reachable".to_string())?;
        let resp = self
            .req_async(ep, "POST", "/v1/plugins/reload", None)
            .await?;
        if !(200..300).contains(&resp.status) {
            return Err(format!(
                "vapord /v1/plugins/reload returned HTTP {}",
                resp.status
            ));
        }
        parse_plugin_list(&resp.body)
    }

    /// Attaches a live PTY process/session/account to a tracked task (`POST /v1/tasks/{id}/attach`).
    pub async fn attach_task(
        &self,
        id: &str,
        req: &AttachTaskRequest,
    ) -> Result<TaskRecord, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_string())?;
        let path = format!("/v1/tasks/{}/attach", encode_path_segment(id));
        let body = serde_json::to_vec(req)
            .map_err(|e| format!("failed to serialize attach request: {e}"))?;
        let resp = self.req_async(ep, "POST", &path, Some(&body)).await?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("vapord {path} returned HTTP {}", resp.status));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid attach task JSON from vapord: {e}"))
    }

    /// Registers a session started in the user's own terminal (`POST /v1/sessions/adopt`) so
    /// its status is tracked like a dispatched task.
    pub async fn adopt_session(&self, req: &AdoptSessionRequest) -> Result<TaskRecord, String> {
        let ep = self
            .endpoint
            .as_ref()
            .ok_or_else(|| "vapord daemon not configured".to_string())?;
        let path = "/v1/sessions/adopt";
        let body = serde_json::to_vec(req)
            .map_err(|e| format!("failed to serialize adopt request: {e}"))?;
        let resp = self.req_async(ep, "POST", path, Some(&body)).await?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("vapord {path} returned HTTP {}", resp.status));
        }
        serde_json::from_slice(&resp.body)
            .map_err(|e| format!("invalid adopt session JSON from vapord: {e}"))
    }

    /// Publishes a lifecycle `PoolEvent` to `vapord` (`POST /v1/events/emit`).
    ///
    /// Best-effort no-op if `vapord` is unreachable or not configured.
    pub async fn emit_event(&self, event: &PoolEvent) -> Result<(), String> {
        let Some(ep) = &self.endpoint else {
            return Ok(());
        };
        let payload = EmitEventRequest {
            event: event.clone(),
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed to serialize pool event: {e}"))?;
        match self
            .req_async(ep, "POST", "/v1/events/emit", Some(&body))
            .await
        {
            Ok(resp) if (200..300).contains(&resp.status) => Ok(()),
            Ok(resp) => Err(format!(
                "vapord /v1/events/emit returned HTTP {}",
                resp.status
            )),
            Err(_) => Ok(()),
        }
    }

    /// Synchronous best-effort wrapper for `emit_event`.
    pub fn emit_event_sync(&self, event: &PoolEvent) -> Result<(), String> {
        let Some(ep) = &self.endpoint else {
            return Ok(());
        };
        let payload = EmitEventRequest {
            event: event.clone(),
        };
        let body = serde_json::to_vec(&payload)
            .map_err(|e| format!("failed to serialize pool event: {e}"))?;
        match self.req_sync(ep, "POST", "/v1/events/emit", Some(&body)) {
            Ok(resp) if (200..300).contains(&resp.status) => Ok(()),
            Ok(resp) => Err(format!(
                "vapord /v1/events/emit returned HTTP {}",
                resp.status
            )),
            Err(_) => Ok(()),
        }
    }

    fn unavailable_claim_reset(&self, account_id: &AccountId) -> ClaimResetResponse {
        let provider = self
            .fallback
            .as_ref()
            .and_then(|fb| fb.list_accounts().ok())
            .and_then(|accounts| {
                accounts
                    .into_iter()
                    .find(|a| &a.id == account_id)
                    .map(|a| a.provider)
            })
            .unwrap_or_else(|| infer_provider_from_id(&account_id.0));
        ClaimResetResponse {
            account_id: account_id.clone(),
            provider,
            status: ClaimResetStatus::Unavailable,
            reason: Some("vapord daemon not reachable".to_string()),
            claim_url: None,
            source: "local".to_string(),
        }
    }
}

fn infer_provider_from_id(id: &str) -> ProviderKind {
    let lower = id.to_ascii_lowercase();
    if lower.starts_with("codex") {
        ProviderKind::Codex
    } else if lower.starts_with("agy") || lower.starts_with("antigravity") {
        ProviderKind::Antigravity
    } else {
        ProviderKind::Claude
    }
}

fn workspace_page_path(
    page: Option<&vapor_proto::WorkspacePage>,
    host: Option<&str>,
) -> Result<String, String> {
    let mut route = String::from("/v1/ui/pages");
    let mut query = Vec::new();
    if let Some(page) = page {
        if !vapor_proto::valid_workspace_page_id(&page.id) {
            return Err("Invalid workspace page".into());
        }
        route.push('/');
        route.push_str(&page.id);
        query.push(format!(
            "plugin_id={}",
            encode_path_segment(&page.plugin_id)
        ));
    }
    if let Some(host) = host.filter(|s| !s.is_empty()) {
        query.push(format!("host_id={}", encode_path_segment(host)));
    }
    if !query.is_empty() {
        route.push('?');
        route.push_str(&query.join("&"));
    }
    Ok(route)
}

fn encode_path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b':');
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn parse_plugin_list(body: &[u8]) -> Result<Vec<PluginInfo>, String> {
    if body.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(list) = serde_json::from_slice::<Vec<PluginInfo>>(body) {
        return Ok(list);
    }
    #[derive(Deserialize)]
    struct PluginListWrapper {
        plugins: Vec<PluginInfo>,
    }
    serde_json::from_slice::<PluginListWrapper>(body)
        .map(|w| w.plugins)
        .map_err(|e| format!("invalid plugins JSON from vapord: {e}"))
}

impl PoolTransport for VaporClient {
    fn trail_binding(&self, token: LeaseToken) -> Option<vapor_proto::TrailLeaseBinding> {
        let endpoint = self.endpoint.as_ref()?;
        match endpoint {
            DaemonEndpoint::Tcp {
                host, base_path, ..
            } if base_path.is_empty()
                && matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1") => {}
            #[cfg(unix)]
            DaemonEndpoint::Unix { path, base_path }
                if path.is_absolute() && base_path.is_empty() => {}
            _ => return None,
        }
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let local_id = vapor_providers::host_identity::load_host_id(&home)?;
        let res = self
            .req_sync(
                endpoint,
                "GET",
                &format!("/v1/trail/leases/{}", token.0),
                None,
            )
            .ok()?;
        if res.status != 200 {
            return None;
        }
        let proof: vapor_proto::TrailLeaseBinding = serde_json::from_slice(&res.body).ok()?;
        (proof.daemon_host == local_id).then_some(proof)
    }

    fn acquire_lease(&self, req: AcquireLeaseRequest) -> Result<Option<Lease>, String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(&req)
                .map_err(|e| format!("failed to serialize acquire request: {e}"))?;
            match self.req_sync(ep, "POST", "/v1/leases/acquire", Some(&body)) {
                Ok(resp) if resp.status == 204 || resp.status == 404 => return Ok(None),
                Ok(resp) if (200..300).contains(&resp.status) => {
                    if resp.body.is_empty() || resp.body.trim_ascii() == b"null" {
                        return Ok(None);
                    }
                    return serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid lease JSON from vapord: {e}"));
                }
                Ok(resp) => {
                    return Err(format!(
                        "vapord /v1/leases/acquire returned HTTP {}",
                        resp.status
                    ));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.acquire_lease(req);
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .acquire_lease(req)
    }

    fn renew_lease(&self, token: LeaseToken, ttl_secs: u64) -> Result<bool, String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(&RenewLeaseBody { token, ttl_secs })
                .map_err(|e| format!("failed to serialize renew request: {e}"))?;
            match self.req_sync(ep, "POST", "/v1/leases/renew", Some(&body)) {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    if resp.body.is_empty() {
                        return Ok(true);
                    }
                    if let Ok(parsed) = serde_json::from_slice::<RenewLeaseResponse>(&resp.body) {
                        return Ok(parsed.renewed);
                    }
                    return serde_json::from_slice::<bool>(&resp.body)
                        .map_err(|e| format!("invalid renew response from vapord: {e}"));
                }
                Ok(resp) if resp.status == 404 || resp.status == 409 => return Ok(false),
                Ok(resp) => {
                    return Err(format!(
                        "vapord /v1/leases/renew returned HTTP {}",
                        resp.status
                    ));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.renew_lease(token, ttl_secs);
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .renew_lease(token, ttl_secs)
    }

    fn release_lease(&self, token: LeaseToken) -> Result<(), String> {
        if let Some(ep) = &self.endpoint {
            let body = serde_json::to_vec(&ReleaseLeaseBody { token })
                .map_err(|e| format!("failed to serialize release request: {e}"))?;
            match self.req_sync(ep, "POST", "/v1/leases/release", Some(&body)) {
                Ok(resp) if (200..300).contains(&resp.status) || resp.status == 404 => {
                    return Ok(());
                }
                Ok(resp) => {
                    return Err(format!(
                        "vapord /v1/leases/release returned HTTP {}",
                        resp.status
                    ));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.release_lease(token);
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .release_lease(token)
    }

    fn list_accounts(&self) -> Result<Vec<AccountRecord>, String> {
        if let Some(ep) = &self.endpoint {
            match self.req_sync(ep, "GET", "/v1/snapshot", None) {
                Ok(resp) if (200..300).contains(&resp.status) => {
                    let snap: PoolSnapshot = serde_json::from_slice(&resp.body)
                        .map_err(|e| format!("invalid snapshot JSON from vapord: {e}"))?;
                    return Ok(snap.accounts);
                }
                Ok(resp) => {
                    return Err(format!("vapord /v1/snapshot returned HTTP {}", resp.status));
                }
                Err(err) => {
                    if let Some(fb) = &self.fallback {
                        return fb.list_accounts();
                    }
                    return Err(err);
                }
            }
        }
        self.fallback
            .as_ref()
            .ok_or_else(|| "no daemon endpoint or local pool configured".to_string())?
            .list_accounts()
    }
}

fn resolve_env_bearer_token(endpoint: &DaemonEndpoint) -> Option<String> {
    for key in [AUTH_TOKEN_ENV, CLOUD_TOKEN_ENV] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    if endpoint.is_tls()
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Some(cfg) = crate::cloud::load_cloud_config(&home)
        && let Ok(configured) = DaemonEndpoint::parse(&cfg.relay_url)
        && endpoint.same_origin(&configured)
        && !cfg.token.trim().is_empty()
    {
        return Some(cfg.token);
    }
    None
}

/// Both executables ship with this sibling transport, so certificate verification and
/// TLS versions match the daemon. The helper receives credentials only after its handshake.
async fn exchange_https(
    endpoint: &DaemonEndpoint,
    request: &[u8],
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<HttpResponse, String> {
    let helper = crate::surface_session::installed_helper().map_err(|e| e.to_string())?;
    let mut child = tokio::process::Command::new(helper)
        .arg("--relay-stream")
        .env_clear()
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start the installed Vapor TLS helper: {e}"))?;
    let mut input = child.stdin.take().ok_or("missing TLS writer")?;
    let mut output = child.stdout.take().ok_or("missing TLS reader")?;
    let origin = format!("https://{}\n", endpoint.host_header());
    tokio::time::timeout(connect_timeout, async {
        input.write_all(origin.as_bytes()).await?;
        let ready = output.read_u8().await?;
        if ready != 1 {
            return Err(std::io::Error::other("invalid TLS handshake response"));
        }
        Ok(())
    })
    .await
    .map_err(|_| "TLS handshake timed out")?
    .map_err(|e| format!("TLS handshake failed: {e}"))?;
    let response = tokio::time::timeout(
        io_timeout,
        exchange_http_async(tokio::io::join(output, input), request),
    )
    .await
    .map_err(|_| "TLS request timed out")??;
    let status = tokio::time::timeout(io_timeout, child.wait())
        .await
        .map_err(|_| "TLS helper shutdown timed out")?
        .map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("TLS response was interrupted".into());
    }
    Ok(response)
}

#[derive(Debug)]
pub(crate) struct HttpResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
}

fn build_http_request(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    bearer_token: Option<&str>,
) -> Vec<u8> {
    let full_path = endpoint.full_path(path);
    let host = endpoint.host_header();
    let payload = body.unwrap_or(&[]);

    let mut req = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(token) = bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if !payload.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        req.push_str("Content-Type: application/json\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    req.push_str("\r\n");

    let mut bytes = req.into_bytes();
    bytes.extend_from_slice(payload);
    bytes
}

#[cfg(test)]
async fn http_request_async(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
) -> Result<HttpResponse, String> {
    http_request_async_with_auth(
        endpoint,
        method,
        path,
        body,
        None,
        CONNECT_TIMEOUT,
        IO_TIMEOUT,
    )
    .await
}

pub(crate) async fn http_request_async_with_timeout(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    http_request_async_with_auth(endpoint, method, path, body, None, timeout, timeout).await
}

enum RequestFailure {
    Connect(std::io::Error),
    Other(String),
}
impl From<String> for RequestFailure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}
impl RequestFailure {
    fn message(self) -> String {
        match self {
            Self::Connect(error) => error.to_string(),
            Self::Other(message) => message,
        }
    }
}

pub(crate) async fn http_request_async_with_auth(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    bearer_token: Option<&str>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<HttpResponse, String> {
    dispatch_http(
        endpoint,
        method,
        path,
        body,
        bearer_token,
        connect_timeout,
        io_timeout,
    )
    .await
    .map_err(RequestFailure::message)
}

async fn dispatch_http(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    bearer_token: Option<&str>,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<HttpResponse, RequestFailure> {
    validate_http_request(method, path, bearer_token)?;
    let raw_req = build_http_request(endpoint, method, path, body, bearer_token);

    match endpoint {
        DaemonEndpoint::Tcp {
            host, port, tls, ..
        } => {
            if *tls {
                return exchange_https(endpoint, &raw_req, connect_timeout, io_timeout)
                    .await
                    .map_err(Into::into);
            }
            let stream =
                tokio::time::timeout(connect_timeout, TcpStream::connect((host.as_str(), *port)))
                    .await
                    .map_err(|_| format!("connect timeout to {host}:{port}"))?
                    .map_err(RequestFailure::Connect)?;
            tokio::time::timeout(io_timeout, exchange_http_async(stream, &raw_req))
                .await
                .map_err(|_| "HTTP request timed out".to_string())?
                .map_err(Into::into)
        }
        #[cfg(unix)]
        DaemonEndpoint::Unix {
            path: sock_path, ..
        } => {
            let stream = tokio::time::timeout(connect_timeout, UnixStream::connect(sock_path))
                .await
                .map_err(|_| format!("connect timeout to socket {}", sock_path.display()))?
                .map_err(RequestFailure::Connect)?;
            tokio::time::timeout(io_timeout, exchange_http_async(stream, &raw_req))
                .await
                .map_err(|_| format!("I/O timeout talking to socket {}", sock_path.display()))?
                .map_err(Into::into)
        }
    }
}

async fn exchange_http_async<S>(mut stream: S, raw_req: &[u8]) -> Result<HttpResponse, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream
        .write_all(raw_req)
        .await
        .map_err(|e| format!("failed to write HTTP request: {e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("failed to flush HTTP request: {e}"))?;

    let mut raw_resp = Vec::new();
    stream
        .read_to_end(&mut raw_resp)
        .await
        .map_err(|e| format!("failed to read HTTP response: {e}"))?;

    parse_http_response(&raw_resp)
}

fn http_request_sync_with_auth(
    endpoint: &DaemonEndpoint,
    method: &str,
    path: &str,
    body: Option<&[u8]>,
    bearer_token: Option<&str>,
) -> Result<HttpResponse, String> {
    validate_http_request(method, path, bearer_token)?;
    let raw_req = build_http_request(endpoint, method, path, body, bearer_token);

    match endpoint {
        DaemonEndpoint::Tcp {
            host, port, tls, ..
        } => {
            if *tls {
                // Blocking clients also run inside async applications. Own this runtime on a
                // scoped thread rather than nesting a Tokio runtime on the calling thread.
                return std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build()
                                .map_err(|e| e.to_string())?
                                .block_on(exchange_https(
                                    endpoint,
                                    &raw_req,
                                    CONNECT_TIMEOUT,
                                    IO_TIMEOUT,
                                ))
                        })
                        .join()
                        .map_err(|_| "TLS worker exited unexpectedly")?
                });
            }
            let mut stream = StdTcpStream::connect((host.as_str(), *port))
                .map_err(|e| format!("failed to connect to {host}:{port}: {e}"))?;
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            exchange_http_sync(&mut stream, &raw_req)
        }
        #[cfg(unix)]
        DaemonEndpoint::Unix {
            path: sock_path, ..
        } => {
            let mut stream = StdUnixStream::connect(sock_path).map_err(|e| {
                format!(
                    "failed to connect to vapord socket {}: {e}",
                    sock_path.display()
                )
            })?;
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
            exchange_http_sync(&mut stream, &raw_req)
        }
    }
}

fn validate_http_request(method: &str, path: &str, token: Option<&str>) -> Result<(), String> {
    if method.is_empty()
        || !method.bytes().all(|ch| ch.is_ascii_uppercase())
        || !path.starts_with('/')
        || path
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || ch.is_control())
        || token.is_some_and(|token| token.chars().any(|ch| ch.is_control()))
    {
        return Err("invalid HTTP request method, target, or credential header".to_string());
    }
    Ok(())
}

fn exchange_http_sync<S: io::Read + io::Write>(
    stream: &mut S,
    raw_req: &[u8],
) -> Result<HttpResponse, String> {
    stream
        .write_all(raw_req)
        .map_err(|e| format!("failed to write HTTP request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("failed to flush HTTP request: {e}"))?;

    let mut raw_resp = Vec::new();
    stream
        .read_to_end(&mut raw_resp)
        .map_err(|e| format!("failed to read HTTP response: {e}"))?;

    parse_http_response(&raw_resp)
}

fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let header_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: missing header terminator".to_string())?;

    let header_bytes = &raw[..header_end];
    let body_bytes = &raw[header_end + 4..];

    let header_str = std::str::from_utf8(header_bytes)
        .map_err(|e| format!("invalid UTF-8 in HTTP headers: {e}"))?;
    let mut lines = header_str.split("\r\n");

    let status_line = lines
        .next()
        .ok_or_else(|| "empty HTTP response".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("malformed HTTP status line: `{status_line}`"))?
        .parse::<u16>()
        .map_err(|e| format!("invalid HTTP status code in `{status_line}`: {e}"))?;

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        decode_chunked_body(body_bytes)?
    } else if let Some(cl) = headers.get("content-length") {
        let len = cl
            .parse::<usize>()
            .map_err(|e| format!("invalid Content-Length `{cl}`: {e}"))?;
        let take = len.min(body_bytes.len());
        body_bytes[..take].to_vec()
    } else {
        body_bytes.to_vec()
    };

    Ok(HttpResponse { status, body })
}

fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            return Err("truncated chunked HTTP body".to_string());
        };
        let size_line = std::str::from_utf8(&input[..crlf])
            .map_err(|e| format!("invalid chunk size line: {e}"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| format!("invalid hex chunk size `{size_hex}`: {e}"))?;
        input = &input[crlf + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size + 2 {
            return Err("truncated chunk payload".to_string());
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    Ok(out)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::TcpListener;
    use vapor_proto::{
        AccountId, AccountReadiness, HostId, ModelTier, ProviderKind, SessionId, SwapEpoch,
    };

    #[test]
    fn standalone_projection_only_admitted_for_direct_local_daemons() {
        for (target, expected) in [
            ("http://127.0.0.1:7845", true),
            ("http://localhost:8432/api/relay", false),
            ("https://vapor.town/api/relay", false),
            ("http://127.0.0.1:8432/custom-workspace", false),
        ] {
            assert_eq!(
                VaporClient::new(target, None)
                    .unwrap()
                    .allows_standalone_view(),
                expected,
                "{target}"
            );
        }
    }

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_path(name: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "vapor-client-test-{name}-{}-{seq}",
            std::process::id()
        ))
    }

    fn sample_account(id: &str) -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: id.to_string(),
            provider: ProviderKind::Claude,
            host_id: None,
            pinned_host: None,
            config_dir: None,
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        }
    }

    #[tokio::test]
    async fn accepted_import_disconnect_never_replays_into_standalone_pool() {
        let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("{e}"),
        };
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            use tokio::io::AsyncReadExt;
            let n = socket.read(&mut buf).await.unwrap();
            assert!(String::from_utf8_lossy(&buf[..n]).starts_with("POST /v1/accounts/import "));
        });
        let local = Arc::new(LocalPoolStore::in_memory());
        let client = VaporClient {
            endpoint: Some(DaemonEndpoint::parse(&format!("http://{addr}")).unwrap()),
            fallback: Some(local.clone()),
            bearer_token: None,
        };
        assert!(client.import_accounts().await.is_err());
        server.await.unwrap();
        assert!(local.snapshot().unwrap().accounts.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires the installed sibling TLS helper and public Vapor health endpoint"]
    async fn installed_tls_transport_reaches_public_health_from_async_and_blocking_clients() {
        let endpoint = DaemonEndpoint::parse("https://vapor.town").unwrap();
        let asynchronous = http_request_async_with_auth(
            &endpoint,
            "GET",
            "/api/health",
            None,
            None,
            Duration::from_secs(15),
            Duration::from_secs(20),
        )
        .await
        .unwrap();
        assert_eq!(asynchronous.status, 200);
        let blocking =
            http_request_sync_with_auth(&endpoint, "GET", "/api/health", None, None).unwrap();
        assert_eq!(blocking.status, 200);
        for response in [asynchronous, blocking] {
            assert!(
                serde_json::from_slice::<serde_json::Value>(&response.body)
                    .unwrap()
                    .is_object()
            );
        }
    }

    #[test]
    fn parses_tcp_and_unix_endpoints() {
        let http_ep = DaemonEndpoint::parse("http://127.0.0.1:7845").unwrap();
        assert_eq!(
            http_ep,
            DaemonEndpoint::Tcp {
                host: "127.0.0.1".to_string(),
                port: 7845,
                base_path: String::new(),
                tls: false,
            }
        );
        assert_eq!(
            http_ep.events_ws_url().as_deref(),
            Some("ws://127.0.0.1:7845/v1/events")
        );

        let ipv6_ep = DaemonEndpoint::parse("http://[::1]:8080/api/").unwrap();
        assert_eq!(
            ipv6_ep,
            DaemonEndpoint::Tcp {
                host: "::1".to_string(),
                port: 8080,
                base_path: "/api".to_string(),
                tls: false,
            }
        );

        let https_ep = DaemonEndpoint::parse("https://vapor.town/relay/").unwrap();
        assert_eq!(
            https_ep,
            DaemonEndpoint::Tcp {
                host: "vapor.town".to_string(),
                port: 443,
                base_path: "/relay".to_string(),
                tls: true,
            }
        );
        assert_eq!(
            https_ep.events_ws_url().as_deref(),
            Some("wss://vapor.town/relay/v1/events")
        );
        assert_eq!(https_ep.host_header(), "vapor.town");

        let req_bytes = build_http_request(&https_ep, "GET", "/v1/snapshot", None, Some("tok-abc"));
        let req_str = String::from_utf8(req_bytes).unwrap();
        assert!(req_str.contains("Authorization: Bearer tok-abc\r\n"));

        #[cfg(unix)]
        for path in ["/tmp/vapord.sock", "/tmp/Vapor Support/vapord.sock"] {
            assert_eq!(
                DaemonEndpoint::parse(&format!("unix://{path}")).unwrap(),
                DaemonEndpoint::Unix {
                    path: PathBuf::from(path),
                    base_path: String::new(),
                }
            );
        }
    }

    #[test]
    fn endpoint_credentials_are_origin_bound_and_headers_reject_injection() {
        let relay = DaemonEndpoint::parse("https://vapor.town").unwrap();
        assert!(relay.same_origin(&DaemonEndpoint::parse("https://vapor.town/api/relay").unwrap()));
        assert!(!relay.same_origin(&DaemonEndpoint::parse("https://another.example").unwrap()));
        assert!(!relay.same_origin(&DaemonEndpoint::parse("http://vapor.town").unwrap()));
        assert!(!relay.same_origin(&DaemonEndpoint::parse("https://vapor.town:444").unwrap()));
        for url in [
            "https://user:secret@vapor.town",
            "https://vapor.town\r\nInjected:yes",
            "https://vapor.town#fragment",
            "https://vapor.town?query",
        ] {
            assert!(DaemonEndpoint::parse(url).is_err());
        }
        assert!(validate_http_request("GET", "/v1/tasks", Some("token\r\nInjected:yes")).is_err());
        assert!(validate_http_request("GET", "/v1/tasks\r\nInjected:yes", None).is_err());
    }

    #[test]
    fn decodes_chunked_http_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n7\r\n\":true}\r\n0\r\n\r\n";
        let resp = parse_http_response(raw).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, br#"{"ok":true}"#);
    }

    #[test]
    fn local_pool_store_persists_and_implements_pool_transport() {
        let path = unique_temp_path("pool.json");
        {
            let store = LocalPoolStore::open(path.clone()).unwrap();
            store.upsert_account(sample_account("claude:a")).unwrap();
            store.upsert_account(sample_account("claude:b")).unwrap();
            let lease = store
                .acquire_lease(AcquireLeaseRequest {
                    session_id: SessionId("s1".into()),
                    host_id: HostId("h1".into()),
                    provider: ProviderKind::Claude,
                    tier: ModelTier::Frontier,
                    exclude_accounts: vec![],
                    allow_model_fallback: true,
                    allow_cross_provider: true,
                    has_queued_images: false,
                    ttl_secs: 60,
                })
                .unwrap()
                .expect("lease");
            assert!(store.renew_lease(lease.token, 120).unwrap());
            store.release_lease(lease.token).unwrap();
        }

        // Reopen and verify persisted accounts.
        let reopened = LocalPoolStore::open(path.clone()).unwrap();
        let accounts = reopened.list_accounts().unwrap();
        assert_eq!(accounts.len(), 2);

        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn http_exchange_round_trips_over_duplex_stream() {
        let ep = DaemonEndpoint::parse("http://127.0.0.1:7845").unwrap();
        let req_bytes = build_http_request(&ep, "GET", "/v1/snapshot", None, None);

        let snap = PoolSnapshot {
            generated_at_secs: 100,
            accounts: vec![sample_account("claude:a")],
            leases: vec![],
            metadata: BTreeMap::new(),
        };
        let snap_json = serde_json::to_string(&snap).unwrap();
        let raw_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{snap_json}",
            snap_json.len()
        );

        let (client_io, mut server_io) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let n = server_io.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(req.starts_with("GET /v1/snapshot HTTP/1.1\r\n"));
            assert!(req.contains("Host: 127.0.0.1:7845\r\n"));
            server_io.write_all(raw_resp.as_bytes()).await.unwrap();
            server_io.shutdown().await.unwrap();
        });

        let resp = exchange_http_async(client_io, &req_bytes).await.unwrap();
        server.await.unwrap();
        assert_eq!(resp.status, 200);
        let decoded: PoolSnapshot = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(decoded, snap);
    }

    #[tokio::test]
    async fn vapor_client_falls_back_to_local_pool_when_daemon_unreachable() {
        let path = unique_temp_path("fallback-pool.json");
        let local = LocalPoolStore::open(path.clone()).unwrap();
        // Port 1 is unreachable (or blocked by sandbox); client should seamlessly fall back.
        let client = VaporClient::new("http://127.0.0.1:1", Some(local)).unwrap();

        let acc = client
            .upsert_account(&sample_account("claude:local-1"))
            .await
            .unwrap();
        assert_eq!(acc.id, AccountId("claude:local-1".into()));

        let snap = client.snapshot().await.unwrap();
        assert_eq!(snap.accounts.len(), 1);

        let probed = client.probe().await.unwrap();
        assert_eq!(probed.accounts.len(), 1);

        let lease = client
            .acquire_lease(&AcquireLeaseRequest {
                session_id: SessionId("s-local".into()),
                host_id: HostId("h-local".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
                exclude_accounts: vec![],
                allow_model_fallback: true,
                allow_cross_provider: true,
                has_queued_images: false,
                ttl_secs: 60,
            })
            .await
            .unwrap()
            .expect("lease from local fallback");
        assert!(client.renew_lease(lease.token, 120).await.unwrap());
        client.release_lease(lease.token).await.unwrap();
        client
            .record_handoff(&HandoffReceipt {
                session_id: SessionId("s-local".into()),
                swap_epoch: SwapEpoch(1),
                from_account: AccountId("claude:local-1".into()),
                to_account: AccountId("claude:local-2".into()),
                to_provider: ProviderKind::Claude,
                committed_at_secs: 200,
            })
            .await
            .unwrap();

        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn new_endpoints_fallback_gracefully_in_standalone_and_offline_modes() {
        let local = LocalPoolStore::in_memory();
        let mut codex_acc = sample_account("codex:work");
        codex_acc.provider = ProviderKind::Codex;
        local.upsert_account(codex_acc).unwrap();

        let standalone = VaporClient::standalone(local);
        let claim = standalone
            .claim_reset(&AccountId("codex:work".into()))
            .await
            .unwrap();
        assert_eq!(claim.status, ClaimResetStatus::Unavailable);
        assert_eq!(claim.provider, ProviderKind::Codex);
        assert_eq!(claim.reason.as_deref(), Some("vapord daemon not reachable"));

        assert!(standalone.list_plugins().await.unwrap().is_empty());
        assert!(standalone.test_plugin("tokscale").await.is_err());
        standalone
            .emit_event(&PoolEvent::LimitHit {
                session_id: SessionId("s1".into()),
                account_id: AccountId("codex:work".into()),
                provider: ProviderKind::Codex,
                reason: "limit".into(),
            })
            .await
            .unwrap();

        // Offline daemon endpoint (port 1 unreachable) also falls back cleanly.
        let offline = VaporClient::new("http://127.0.0.1:1", None).unwrap();
        let offline_claim = offline
            .claim_reset(&AccountId("codex:work".into()))
            .await
            .unwrap();
        assert_eq!(offline_claim.status, ClaimResetStatus::Unavailable);
        assert_eq!(
            offline_claim.reason.as_deref(),
            Some("vapord daemon not reachable")
        );
        assert!(offline.list_plugins().await.unwrap().is_empty());
        offline
            .emit_event(&PoolEvent::LimitHit {
                session_id: SessionId("s1".into()),
                account_id: AccountId("codex:work".into()),
                provider: ProviderKind::Codex,
                reason: "limit".into(),
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn tcp_http_client_talks_to_mock_vapord() {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("bind failed: {e}"),
        };
        let addr = listener.local_addr().unwrap();

        // Probe whether loopback connect is permitted in this execution environment.
        match TcpStream::connect(addr).await {
            Ok(probe) => {
                drop(probe);
                let _ = listener.accept().await;
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("probe connect failed: {e}"),
        }

        let server = tokio::spawn(async move {
            for _ in 0..16 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.starts_with("GET /v1/health ") {
                    ("200 OK", r#"{"status":"ok","version":"0.1.0"}"#.to_string())
                } else if first_line.starts_with("GET /v1/snapshot ") {
                    let snap = PoolSnapshot {
                        generated_at_secs: 100,
                        accounts: vec![sample_account("claude:a")],
                        leases: vec![],
                        metadata: BTreeMap::new(),
                    };
                    ("200 OK", serde_json::to_string(&snap).unwrap())
                } else if first_line.starts_with("POST /v1/probe ") {
                    let snap = PoolSnapshot {
                        generated_at_secs: 101,
                        accounts: vec![sample_account("claude:a")],
                        leases: vec![],
                        metadata: BTreeMap::new(),
                    };
                    ("200 OK", serde_json::to_string(&snap).unwrap())
                } else if first_line.starts_with("POST /v1/accounts/import ") {
                    let resp = ImportAccountsResponse {
                        inventory: vec![],
                        imported: vec![sample_account("claude:a")],
                        skipped: vec![AccountId("codex:existing".into())],
                    };
                    ("200 OK", serde_json::to_string(&resp).unwrap())
                } else if first_line.starts_with("POST /v1/accounts/claude:a/hold ") {
                    let mut acc = sample_account("claude:a");
                    acc.readiness = AccountReadiness::Held {
                        reason: "maintenance".into(),
                    };
                    ("200 OK", serde_json::to_string(&acc).unwrap())
                } else if first_line.starts_with("POST /v1/accounts/claude:a/unhold ") {
                    (
                        "200 OK",
                        serde_json::to_string(&sample_account("claude:a")).unwrap(),
                    )
                } else if first_line.starts_with("DELETE /v1/accounts/claude:a?force=true ") {
                    let resp = RemoveAccountResponse {
                        removed: true,
                        revoked_leases: 1,
                    };
                    ("200 OK", serde_json::to_string(&resp).unwrap())
                } else if first_line.starts_with("POST /v1/accounts/codex:a/claim-reset ") {
                    let resp = ClaimResetResponse {
                        account_id: AccountId("codex:a".into()),
                        provider: ProviderKind::Codex,
                        status: ClaimResetStatus::Restored,
                        reason: Some("redeemed earned reset".into()),
                        claim_url: None,
                        source: "native:codex".into(),
                    };
                    ("200 OK", serde_json::to_string(&resp).unwrap())
                } else if first_line.starts_with("POST /v1/accounts ") {
                    (
                        "200 OK",
                        serde_json::to_string(&sample_account("claude:a")).unwrap(),
                    )
                } else if first_line.starts_with("POST /v1/leases/acquire ") {
                    let lease = Lease {
                        token: LeaseToken(7),
                        session_id: SessionId("s1".into()),
                        host_id: HostId("h1".into()),
                        account_id: AccountId("claude:a".into()),
                        provider: ProviderKind::Claude,
                        tier: ModelTier::Frontier,
                        acquired_at_secs: 100,
                        expires_at_secs: 400,
                    };
                    ("200 OK", serde_json::to_string(&lease).unwrap())
                } else if first_line.starts_with("POST /v1/leases/renew ") {
                    ("200 OK", r#"{"renewed":true}"#.to_string())
                } else if first_line.starts_with("POST /v1/leases/release ") {
                    ("204 No Content", String::new())
                } else if first_line.starts_with("POST /v1/handoffs ") {
                    ("201 Created", String::new())
                } else if first_line.starts_with("GET /v1/plugins ") {
                    let plugins = vec![PluginInfo {
                        name: "tokscale".into(),
                        mode: "hook".into(),
                        events: vec!["session_ended".into()],
                        capabilities: vec![],
                        command: vec!["tokscale".into(), "sync".into()],
                        manifest_path: "/tmp/plugins/tokscale/plugin.toml".into(),
                        enabled: true,
                        builtin: false,
                        last_error: None,
                        last_run_secs: None,
                    }];
                    ("200 OK", serde_json::to_string(&plugins).unwrap())
                } else if first_line.starts_with("POST /v1/plugins/tokscale/test ") {
                    ("200 OK", r#"{"output":"synced 42 tokens"}"#.to_string())
                } else if first_line.starts_with("POST /v1/events/emit ") {
                    ("202 Accepted", String::new())
                } else {
                    ("404 Not Found", String::new())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = VaporClient::new(&format!("http://{addr}"), None).unwrap();
        assert!(client.health().await.unwrap());
        let snap = client.snapshot().await.unwrap();
        assert_eq!(snap.accounts.len(), 1);
        let probed = client.probe().await.unwrap();
        assert_eq!(probed.generated_at_secs, 101);
        let acc = client
            .upsert_account(&sample_account("claude:a"))
            .await
            .unwrap();
        assert_eq!(acc.id, AccountId("claude:a".into()));

        let lease = client
            .acquire_lease(&AcquireLeaseRequest {
                session_id: SessionId("s1".into()),
                host_id: HostId("h1".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
                exclude_accounts: vec![],
                allow_model_fallback: true,
                allow_cross_provider: true,
                has_queued_images: false,
                ttl_secs: 300,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(lease.token, LeaseToken(7));
        assert!(client.renew_lease(lease.token, 300).await.unwrap());
        client.release_lease(lease.token).await.unwrap();
        client
            .record_handoff(&HandoffReceipt {
                session_id: SessionId("s1".into()),
                swap_epoch: SwapEpoch(1),
                from_account: AccountId("claude:a".into()),
                to_account: AccountId("claude:b".into()),
                to_provider: ProviderKind::Claude,
                committed_at_secs: 120,
            })
            .await
            .unwrap();

        let claim = client
            .claim_reset(&AccountId("codex:a".into()))
            .await
            .unwrap();
        assert_eq!(claim.status, ClaimResetStatus::Restored);
        assert_eq!(claim.source, "native:codex");

        let plugins = client.list_plugins().await.unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].name, "tokscale");

        let test_out = client.test_plugin("tokscale").await.unwrap();
        assert_eq!(test_out, "synced 42 tokens");

        client
            .emit_event(&PoolEvent::SessionStarted {
                session_id: SessionId("s1".into()),
                account_id: AccountId("claude:a".into()),
                provider: ProviderKind::Claude,
                cwd: "/tmp".into(),
                started_at_secs: 100,
            })
            .await
            .unwrap();

        let imported = client.import_accounts().await.unwrap();
        assert_eq!(imported.imported.len(), 1);
        assert_eq!(imported.skipped, vec![AccountId("codex:existing".into())]);

        let held = client
            .hold_account(&AccountId("claude:a".into()), Some("maintenance"))
            .await
            .unwrap();
        assert_eq!(
            held.readiness,
            AccountReadiness::Held {
                reason: "maintenance".into()
            }
        );

        let unheld = client
            .unhold_account(&AccountId("claude:a".into()))
            .await
            .unwrap();
        assert_eq!(unheld.readiness, AccountReadiness::Ready);

        let removed = client
            .remove_account(&AccountId("claude:a".into()), true)
            .await
            .unwrap();
        assert!(removed.removed);
        assert_eq!(removed.revoked_leases, 1);

        server.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_socket_http_client_works() {
        use tokio::net::UnixListener;

        let sock_path = unique_temp_path("vapord.sock");
        let _ = fs::remove_file(&sock_path);
        let listener = match UnixListener::bind(&sock_path) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return,
            Err(e) => panic!("unix bind failed: {e}"),
        };

        // Probe whether UDS connect is permitted in this execution environment.
        match UnixStream::connect(&sock_path).await {
            Ok(probe) => {
                drop(probe);
                let _ = listener.accept().await;
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                let _ = fs::remove_file(&sock_path);
                return;
            }
            Err(e) => panic!("unix probe connect failed: {e}"),
        }

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 1024];
            let _ = sock.read(&mut buf).await.unwrap();
            let resp = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = VaporClient::new(&format!("unix://{}", sock_path.display()), None).unwrap();
        let resp = http_request_async(client.endpoint().unwrap(), "GET", "/healthz", None)
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");

        server.await.unwrap();
        let _ = fs::remove_file(&sock_path);
    }
}

#[cfg(test)]
mod native_page_link_tests {
    use super::*;

    #[test]
    fn native_link_encodes_descriptor_and_requires_verified_local_or_remote_host() {
        let remote = VaporClient::new("https://relay.example.invalid/api/relay", None).unwrap();
        let local = VaporClient::new("http://127.0.0.1:7845", None).unwrap();
        let page = vapor_proto::WorkspacePage {
            id: "report".into(),
            title: "Reports".into(),
            plugin_id: "@sample/with&field".into(),
        };
        assert!(remote.native_page_link(&page, Some("host-a")).is_none());
        let remote = remote.with_bearer_token(Some("test-device".into()));
        let plaintext = VaporClient::new("http://relay.example.invalid/api/relay", None)
            .unwrap()
            .with_bearer_token(Some("test-device".into()));
        assert!(plaintext.native_page_link(&page, Some("host-a")).is_none());
        assert!(remote.native_page_link(&page, None).is_none());
        assert_eq!(
            remote.native_page_link(&page, Some("host-2.a")).as_deref(),
            Some(
                "vapor://workspace/page?id=report&plugin_id=%40sample%2Fwith%26field&host_id=host-2.a"
            )
        );
        assert_eq!(
            local.native_page_link(&page, None).is_some(),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            local.native_page_link(&page, Some("local-id")).as_deref(),
            Some(
                "vapor://workspace/page?id=report&plugin_id=%40sample%2Fwith%26field&host_id=local-id"
            )
        );
        if cfg!(target_os = "macos") {
            assert_eq!(
                local.native_page_link(&page, None).as_deref(),
                Some("vapor://workspace/page?id=report&plugin_id=%40sample%2Fwith%26field")
            );
        }
        assert!(remote.native_page_link(&page, Some("host&other")).is_none());
        assert!(local.native_page_link(&page, Some("\u{1b}")).is_none());
    }
}
