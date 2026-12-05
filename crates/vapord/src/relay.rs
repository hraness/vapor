//! Outbound Cloud Relay Agent (`UserPoolDO` WebSocket bridge) for `vapord`.
//!
//! Connects outbound over WSS to `<relay_ws_origin>/api/relay/agent/ws?hostId=...&hostName=...`
//! with `Authorization: Bearer <token>`, sends a `host_hello` snapshot on connect, streams
//! live `PoolEvent`s as `pool_event` frames, and executes incoming `rpc_request` frames
//! directly against `vapord`'s in-process Axum `Router`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, header};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::watch;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tower::ServiceExt;
use vapor_proto::{AccountRecord, HostId, Lease, PoolEvent, ProjectInfo, TaskRecord};

use crate::http::router;
use crate::state::DaemonState;

/// Default Cloud Relay base URL when `--relay` is enabled without `--relay-url`.
pub const DEFAULT_RELAY_URL: &str = "https://vapor.town";

/// Pricing URL printed when the relay rejects a connection with `402 Payment Required`.
pub const PRICING_URL: &str = "https://vapor.town/pricing";

const VERSION: &str = env!("CARGO_PKG_VERSION");
const INITIAL_BACKOFF_SECS: u64 = 1;
const MAX_BACKOFF_SECS: u64 = 30;
const PAYMENT_REQUIRED_BACKOFF_SECS: u64 = 30;

/// On-disk cloud credentials persisted by `vapor login` at `~/.config/vapor/cloud.json`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloudConfig {
    pub relay_url: String,
    pub token: String,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub host_id: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
}

/// Returns `<home>/.config/vapor/cloud.json`.
pub fn cloud_config_path(home: &Path) -> PathBuf {
    home.join(".config").join("vapor").join("cloud.json")
}

/// Loads `~/.config/vapor/cloud.json` if present and valid.
pub fn load_cloud_config(home: &Path) -> Option<CloudConfig> {
    let path = cloud_config_path(home);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<CloudConfig>(&raw).ok()
}

/// Stable machine identity lives independently of account sign-in and display name.
/// Existing enrolled IDs migrate once so their device-token binding remains valid.
pub fn load_or_create_host_id(home: &Path) -> std::io::Result<HostId> {
    use std::io::{Read, Write};
    fn valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= 200
            && id
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.' | b':'))
    }
    fn read_id(path: &Path) -> std::io::Result<HostId> {
        let mut raw = String::new();
        std::fs::File::open(path)?
            .take(512)
            .read_to_string(&mut raw)?;
        let id = raw.trim();
        if !valid_id(id) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid persisted Vapor host identity",
            ));
        }
        Ok(HostId(id.to_string()))
    }
    let parent = home.join(".config/vapor");
    let path = parent.join("host-id");
    match read_id(&path) {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(&parent)?;
    let id = load_cloud_config(home)
        .and_then(|config| config.host_id)
        .filter(|id| valid_id(id))
        .unwrap_or_else(|| format!("host_{:032x}", rand::random::<u128>()));
    let temporary = parent.join(format!(
        ".host-id.{}.{:032x}",
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut owned_temporary = false;
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        owned_temporary = true;
        writeln!(file, "{id}")?;
        file.sync_all()?;
        // Linking a complete file publishes it atomically without replacing another
        // process's identity if two daemon launches race at first install.
        std::fs::hard_link(&temporary, &path)
    })();
    if owned_temporary {
        let _ = std::fs::remove_file(&temporary);
    }
    match result {
        Ok(()) => Ok(HostId(id)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_id(&path),
        Err(error) => Err(error),
    }
}

/// Runtime configuration for the outbound Cloud Relay Agent.
#[derive(Clone, PartialEq, Eq)]
pub struct RelayConfig {
    pub relay_url: String,
    pub token: String,
    pub host_id: String,
    pub host_name: String,
}

impl std::fmt::Debug for RelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayConfig")
            .field("relay_url", &self.relay_url)
            .field("token", &"[redacted]")
            .field("host_id", &self.host_id)
            .field("host_name", &self.host_name)
            .finish()
    }
}

impl RelayConfig {
    /// Builds the full WebSocket agent URL:
    /// `<ws_origin>/api/relay/agent/ws?hostId=<host_id>&hostName=<host_name>`.
    pub fn agent_ws_url(&self) -> Result<String, String> {
        let ws_origin = http_to_ws_origin(&self.relay_url)?;
        Ok(format!(
            "{ws_origin}/api/relay/agent/ws?hostId={}&hostName={}",
            percent_encode_query(&self.host_id),
            percent_encode_query(&self.host_name),
        ))
    }
}

/// Converts an `http://`, `https://`, `ws://`, or `wss://` base URL into a WebSocket origin
/// without trailing slashes.
pub fn http_to_ws_origin(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let uri: axum::http::Uri = trimmed
        .parse()
        .map_err(|_| "invalid relay origin".to_string())?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| "relay URL needs a scheme".to_string())?;
    let host = uri
        .host()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| "relay URL needs a host".to_string())?;
    let authority = uri
        .authority()
        .ok_or_else(|| "relay URL needs a host".to_string())?;
    if authority.as_str().contains('@') || uri.query().is_some() || !matches!(uri.path(), "" | "/")
    {
        return Err(
            "relay URL must be an origin without user information, path, or query".to_string(),
        );
    }
    let secure = matches!(scheme, "https" | "wss");
    if !secure && !matches!(scheme, "http" | "ws") {
        return Err("unsupported relay URL scheme".to_string());
    }
    let loopback = host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !secure && !loopback {
        return Err("relay requires TLS outside loopback development".to_string());
    }
    Ok(format!(
        "{}://{authority}",
        if secure { "wss" } else { "ws" }
    ))
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        let safe = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Serialize)]
struct HostHelloMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "hostId")]
    host_id: &'a str,
    #[serde(rename = "hostName")]
    host_name: &'a str,
    accounts: Vec<AccountRecord>,
    leases: Vec<Lease>,
    tasks: Vec<TaskRecord>,
    projects: Vec<ProjectInfo>,
    version: &'static str,
}

#[derive(Debug, Serialize)]
struct PoolEventMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(rename = "hostId")]
    host_id: &'a str,
    event: &'a PoolEvent,
}

#[derive(Debug, Deserialize)]
struct IncomingRelayMessage {
    #[serde(rename = "type")]
    kind: String,
    #[serde(alias = "requestId", default)]
    request_id: Option<String>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    body: Option<Value>,
}

#[derive(Debug, Serialize)]
struct RpcResponseMessage {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: String,
    status: u16,
    body: Value,
}

/// Outcome of a single relay connection attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelaySessionOutcome {
    Shutdown,
    PaymentRequired,
    Disconnected(String),
}

/// Runs the Cloud Relay Agent loop with capped exponential backoff (`1s..30s`) until
/// `shutdown_rx` signals shutdown.
pub async fn run_relay_agent(
    cfg: RelayConfig,
    state: DaemonState,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    install_tls_provider();

    let mut backoff_secs = INITIAL_BACKOFF_SECS;
    let mut logged_payment_required = false;

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let connected_at = tokio::time::Instant::now();
        let outcome = run_relay_session(&cfg, &state, &mut shutdown_rx).await;

        match outcome {
            RelaySessionOutcome::Shutdown => break,
            RelaySessionOutcome::PaymentRequired => {
                if !logged_payment_required {
                    eprintln!(
                        "vapord relay: subscription required (HTTP 402 Payment Required). \
                         Activate Vapor Cloud at {PRICING_URL}"
                    );
                    logged_payment_required = true;
                }
                backoff_secs = PAYMENT_REQUIRED_BACKOFF_SECS;
            }
            RelaySessionOutcome::Disconnected(reason) => {
                logged_payment_required = false;
                if connected_at.elapsed() >= Duration::from_secs(10) {
                    backoff_secs = INITIAL_BACKOFF_SECS;
                }
                eprintln!("vapord relay: disconnected ({reason}); reconnecting in {backoff_secs}s");
            }
        }

        let wait = Duration::from_secs(backoff_secs);
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }

        backoff_secs = (backoff_secs.saturating_mul(2)).min(MAX_BACKOFF_SECS);
    }
}

/// Connects once to the Cloud Relay and pumps `host_hello`, `pool_event`, and `rpc_request`
/// frames until disconnected or shutdown.
pub async fn run_relay_session(
    cfg: &RelayConfig,
    state: &DaemonState,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> RelaySessionOutcome {
    install_tls_provider();

    let ws_url = match cfg.agent_ws_url() {
        Ok(u) => u,
        Err(err) => return RelaySessionOutcome::Disconnected(err),
    };

    let mut request = match ws_url.into_client_request() {
        Ok(req) => req,
        Err(err) => {
            return RelaySessionOutcome::Disconnected(format!("invalid relay WS request: {err}"));
        }
    };

    let auth_value = match HeaderValue::from_str(&format!("Bearer {}", cfg.token)) {
        Ok(val) => val,
        Err(err) => {
            return RelaySessionOutcome::Disconnected(format!("invalid relay token header: {err}"));
        }
    };
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, auth_value);

    let ws_stream = tokio::select! {
        res = connect_async(request) => match res {
            Ok((stream, _resp)) => stream,
            Err(WsError::Http(resp)) if resp.status().as_u16() == 402 => {
                return RelaySessionOutcome::PaymentRequired;
            }
            Err(err) => {
                return RelaySessionOutcome::Disconnected(format!("connect failed: {err}"));
            }
        },
        _ = shutdown_rx.changed() => {
            if *shutdown_rx.borrow() {
                return RelaySessionOutcome::Shutdown;
            }
            return RelaySessionOutcome::Disconnected("shutdown signaled".to_string());
        }
    };

    eprintln!("vapord relay: connected to {}", cfg.relay_url);

    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    // Subscribe before taking the initial snapshot so no live PoolEvent is dropped.
    let mut event_rx = state.subscribe();
    let hello_json = match encode_host_hello(cfg, state).await {
        Ok(s) => s,
        Err(err) => {
            return RelaySessionOutcome::Disconnected(format!(
                "failed to serialize host_hello: {err}"
            ));
        }
    };

    if let Err(err) = ws_tx.send(Message::Text(hello_json.into())).await {
        return RelaySessionOutcome::Disconnected(format!("failed to send host_hello: {err}"));
    }

    // Internal in-process router for executing relay-dispatched RPCs without local HTTP auth.
    let rpc_router = router(state.clone());
    let refresh_period = Duration::from_secs(30);
    let mut refresh =
        tokio::time::interval_at(tokio::time::Instant::now() + refresh_period, refresh_period);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = refresh.tick() => {
                // Refresh discovery and keep the outbound connection alive while idle.
                if let Ok(payload) = encode_host_hello(cfg, state).await
                    && let Err(err) = ws_tx.send(Message::Text(payload.into())).await
                {
                    return RelaySessionOutcome::Disconnected(format!("send refreshed host state failed: {err}"));
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = ws_tx.send(Message::Close(None)).await;
                    return RelaySessionOutcome::Shutdown;
                }
            }
            ev = event_rx.recv() => {
                match ev {
                    Ok(event) => {
                        let msg = PoolEventMessage {
                            kind: "pool_event",
                            host_id: &cfg.host_id,
                            event: &event,
                        };
                        match serialize_remote_message(&msg) {
                            Ok(payload) => {
                                if let Err(err) = ws_tx.send(Message::Text(payload.into())).await {
                                    return RelaySessionOutcome::Disconnected(format!("send pool_event failed: {err}"));
                                }
                            }
                            Err(err) => {
                                eprintln!("vapord relay: failed to serialize pool_event: {err}");
                            }
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        if let Ok(payload) = encode_host_hello(cfg, state).await
                            && let Err(err) = ws_tx.send(Message::Text(payload.into())).await
                        {
                            return RelaySessionOutcome::Disconnected(format!("send resync snapshot failed: {err}"));
                        }
                    }
                    Err(RecvError::Closed) => {
                        return RelaySessionOutcome::Shutdown;
                    }
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if let Some(reply) = handle_incoming_text(&rpc_router, &text).await
                            && let Err(err) = ws_tx.send(Message::Text(reply.into())).await
                        {
                            return RelaySessionOutcome::Disconnected(format!("send rpc_response failed: {err}"));
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(err) = ws_tx.send(Message::Pong(payload)).await {
                            return RelaySessionOutcome::Disconnected(format!("send pong failed: {err}"));
                        }
                    }
                    Some(Ok(Message::Close(_))) => {
                        return RelaySessionOutcome::Disconnected("server closed connection".to_string());
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        return RelaySessionOutcome::Disconnected(format!("read error: {err}"));
                    }
                    None => {
                        return RelaySessionOutcome::Disconnected("stream ended".to_string());
                    }
                }
            }
        }
    }
}

async fn encode_host_hello(
    cfg: &RelayConfig,
    state: &DaemonState,
) -> Result<String, serde_json::Error> {
    let snapshot = state.snapshot().await;
    let hello = HostHelloMessage {
        kind: "host_hello",
        host_id: &cfg.host_id,
        host_name: &cfg.host_name,
        accounts: snapshot.accounts,
        leases: snapshot.leases,
        tasks: state.list_tasks(),
        projects: state.list_projects().await,
        version: VERSION,
    };
    serialize_remote_message(&hello)
}

async fn handle_incoming_text(rpc_router: &Router, text: &str) -> Option<String> {
    let msg: IncomingRelayMessage = match serde_json::from_str(text) {
        Ok(m) => m,
        Err(_) => return None,
    };

    if msg.kind != "rpc_request" {
        return None;
    }

    let request_id = msg
        .request_id
        .filter(|id| !id.is_empty() && id.len() <= 128)?;
    let method = msg.method.as_deref().unwrap_or("GET");
    let path = msg.path.as_deref().unwrap_or("/");

    let (status, body) = execute_rpc(rpc_router, method, path, msg.body).await;
    let resp = RpcResponseMessage {
        kind: "rpc_response",
        request_id,
        status,
        body,
    };
    serialize_remote_message(&resp).ok()
}

// Keep TLS's vetted ring implementation without an additional C++ toolchain.
#[allow(deprecated)]
fn install_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Every egress path uses this boundary, including RPCs, so credential-directory
/// bindings and private transcript locations never leave the host.
fn serialize_remote_message(value: &impl Serialize) -> Result<String, serde_json::Error> {
    fn redact(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                fields.remove("config_dir");
                fields.remove("transcript_path");
                for field in fields.values_mut() {
                    redact(field);
                }
            }
            Value::Array(items) => {
                for item in items {
                    redact(item);
                }
            }
            _ => {}
        }
    }
    let mut value = serde_json::to_value(value)?;
    redact(&mut value);
    serde_json::to_string(&value)
}

/// Executes a single RPC request directly against `vapord`'s Axum `Router` using `oneshot`.
pub async fn execute_rpc(
    rpc_router: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let parsed_method = match Method::from_bytes(method.trim().as_bytes()) {
        Ok(m) => m,
        Err(_) => {
            return (
                400,
                serde_json::json!({ "error": format!("invalid HTTP method: {method}") }),
            );
        }
    };

    let endpoint = path.split('?').next().unwrap_or(path);
    let segments: Vec<&str> = endpoint.split('/').collect();
    let allowed = match (parsed_method.as_str(), segments.as_slice()) {
        ("GET", ["", "v1", "health" | "snapshot" | "tasks" | "projects"]) => true,
        ("POST", ["", "v1", "dispatch" | "probe"]) => true,
        ("POST", ["", "v1", "accounts", id, "hold" | "unhold" | "claim-reset"])
        | ("DELETE", ["", "v1", "accounts", id])
        | ("POST", ["", "v1", "tasks", id, "focus"])
        | ("DELETE", ["", "v1", "tasks", id]) => !id.is_empty(),
        _ => false,
    };
    if !allowed {
        return (
            403,
            serde_json::json!({ "error": "endpoint is unavailable through Cloud Relay" }),
        );
    }

    if !path.starts_with('/') {
        return (
            400,
            serde_json::json!({ "error": format!("invalid RPC path: {path}") }),
        );
    }

    let mut builder = Request::builder().method(parsed_method).uri(path);
    let req_body = match body {
        Some(val) if !val.is_null() => {
            let bytes = match serde_json::to_vec(&val) {
                Ok(b) => b,
                Err(err) => {
                    return (
                        400,
                        serde_json::json!({ "error": format!("invalid JSON body: {err}") }),
                    );
                }
            };
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(bytes)
        }
        _ => Body::empty(),
    };

    let request = match builder.body(req_body) {
        Ok(r) => r,
        Err(err) => {
            return (
                400,
                serde_json::json!({ "error": format!("failed to build RPC request: {err}") }),
            );
        }
    };

    let response = match rpc_router.clone().oneshot(request).await {
        Ok(resp) => resp,
        Err(err) => {
            return (
                500,
                serde_json::json!({ "error": format!("router error: {err}") }),
            );
        }
    };

    let status = response.status().as_u16();
    let collected = match response.into_body().collect().await {
        Ok(c) => c.to_bytes(),
        Err(err) => {
            return (
                500,
                serde_json::json!({ "error": format!("failed to read RPC response body: {err}") }),
            );
        }
    };

    let body_json = if collected.is_empty() {
        Value::Null
    } else if let Ok(v) = serde_json::from_slice::<Value>(&collected) {
        v
    } else {
        Value::String(String::from_utf8_lossy(&collected).into_owned())
    };

    (status, body_json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ws::{Message as AxumWsMessage, WebSocketUpgrade};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::IntoResponse;
    use axum::routing::get;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use vapor_core::RoutingPolicy;
    use vapor_proto::{AccountId, AccountReadiness, HostId, ProviderKind};

    #[test]
    fn same_named_hosts_get_distinct_persisted_install_ids_and_restart_stable() {
        let root = std::env::temp_dir().join(format!(
            "vapor-host-identity-{:032x}",
            rand::random::<u128>()
        ));
        let first_home = root.join("first/MacBook-Pro");
        let second_home = root.join("second/MacBook-Pro");
        let first = load_or_create_host_id(&first_home).unwrap();
        let second = load_or_create_host_id(&second_home).unwrap();
        assert_ne!(first, second);
        assert_eq!(load_or_create_host_id(&first_home).unwrap(), first);
        assert_eq!(load_or_create_host_id(&second_home).unwrap(), second);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(first_home.join(".config/vapor/host-id"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_first_launches_publish_one_complete_host_identity() {
        let home = std::sync::Arc::new(
            std::env::temp_dir().join(format!("vapor-host-race-{:032x}", rand::random::<u128>())),
        );
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let home = home.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create_host_id(&home).unwrap()
                })
            })
            .collect();
        let ids: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(ids.iter().all(|id| id == &ids[0]));
        std::fs::remove_dir_all(&*home).unwrap();
    }

    #[test]
    fn enrolled_host_identity_migrates_once_and_survives_signout() {
        let home = std::env::temp_dir().join(format!(
            "vapor-host-migration-{:032x}",
            rand::random::<u128>()
        ));
        let config = cloud_config_path(&home);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            r#"{"relay_url":"https://vapor.town","token":"fixture","host_id":"host-enrolled"}"#,
        )
        .unwrap();
        assert_eq!(load_or_create_host_id(&home).unwrap().0, "host-enrolled");
        std::fs::remove_file(config).unwrap();
        assert_eq!(load_or_create_host_id(&home).unwrap().0, "host-enrolled");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn relay_golden_fixture_matches_rust_types_and_redaction_boundary() {
        let v1: Value =
            serde_json::from_str(include_str!("../../vapor-proto/fixtures/v1.json")).unwrap();
        let fixture: Value =
            serde_json::from_str(include_str!("../../vapor-proto/fixtures/relay-v1.json")).unwrap();
        let snapshot: vapor_proto::PoolSnapshot =
            serde_json::from_value(v1["pool_snapshot"].clone()).unwrap();
        let mut task: TaskRecord = serde_json::from_value(v1["task_record"].clone()).unwrap();
        task.host_id = Some(HostId("mac-studio".to_string()));
        let mut project: ProjectInfo = serde_json::from_value(v1["project_info"].clone()).unwrap();
        project.host_id = Some(HostId("mac-studio".to_string()));
        let hello = HostHelloMessage {
            kind: "host_hello",
            host_id: "mac-studio",
            host_name: "Mac Studio",
            accounts: snapshot.accounts,
            leases: snapshot.leases,
            tasks: vec![task],
            projects: vec![project],
            // Release versions are data, independent from the v1 wire schema.
            version: "0.1.0",
        };
        let encoded: Value =
            serde_json::from_str(&serialize_remote_message(&hello).unwrap()).unwrap();
        assert_eq!(encoded, fixture["host_hello"]);
        for (name, raw) in v1["pool_events"].as_object().unwrap() {
            let event: PoolEvent = serde_json::from_value(raw.clone()).unwrap();
            let envelope = PoolEventMessage {
                kind: "pool_event",
                host_id: "mac-studio",
                event: &event,
            };
            let encoded: Value =
                serde_json::from_str(&serialize_remote_message(&envelope).unwrap()).unwrap();
            assert_eq!(encoded, fixture["pool_events"][name]);
        }
        let request: IncomingRelayMessage =
            serde_json::from_value(fixture["rpc_request"].clone()).unwrap();
        assert_eq!(request.request_id.as_deref(), Some("rpc-fixture-1"));
        let response = RpcResponseMessage {
            kind: "rpc_response",
            request_id: request.request_id.unwrap(),
            status: 200,
            body: serde_json::json!({"ok":true}),
        };
        let encoded: Value =
            serde_json::from_str(&serialize_remote_message(&response).unwrap()).unwrap();
        assert_eq!(encoded, fixture["rpc_response"]);
    }

    #[test]
    fn builds_agent_ws_url_for_https_and_http() {
        let cfg = RelayConfig {
            relay_url: "https://vapor.town/".to_string(),
            token: "tok-123".to_string(),
            host_id: "mac book".to_string(),
            host_name: "MacBook Pro".to_string(),
        };
        assert_eq!(
            cfg.agent_ws_url().unwrap(),
            "wss://vapor.town/api/relay/agent/ws?hostId=mac%20book&hostName=MacBook%20Pro"
        );

        let local_cfg = RelayConfig {
            relay_url: "http://127.0.0.1:8787".to_string(),
            token: "tok".to_string(),
            host_id: "dev".to_string(),
            host_name: "dev".to_string(),
        };
        assert_eq!(
            local_cfg.agent_ws_url().unwrap(),
            "ws://127.0.0.1:8787/api/relay/agent/ws?hostId=dev&hostName=dev"
        );
    }

    #[test]
    fn cloud_origins_require_tls_and_never_accept_embedded_credentials() {
        for url in [
            "http://example.com",
            "ws://example.com",
            "https://u:pass@example.com",
            "https://example.com/api",
            "https://example.com?token=secret",
        ] {
            assert!(http_to_ws_origin(url).is_err(), "accepted {url}");
        }
        assert_eq!(
            http_to_ws_origin("https://example.com").unwrap(),
            "wss://example.com"
        );
        assert_eq!(
            http_to_ws_origin("http://[::1]:8787").unwrap(),
            "ws://[::1]:8787"
        );
    }

    #[tokio::test]
    async fn relay_rpc_cannot_reach_local_only_configuration_or_plugins() {
        let state = DaemonState::new(RoutingPolicy::default(), None, None);
        let app = router(state);
        for (method, path) in [
            ("POST", "/v1/accounts"),
            ("POST", "/v1/accounts/import"),
            ("POST", "/v1/events/emit"),
            ("POST", "/v1/plugins/arbitrary/test"),
            ("POST", "/v1/leases/acquire"),
            ("POST", "/v1/tasks/id/attach"),
        ] {
            assert_eq!(
                execute_rpc(&app, method, path, Some(serde_json::json!({})))
                    .await
                    .0,
                403
            );
        }
    }

    #[tokio::test]
    async fn relay_sends_host_hello_forwards_pool_events_and_handles_rpc_requests() {
        let state = DaemonState::new(RoutingPolicy::default(), None, None)
            .with_host_id(HostId("mac-relay-test".to_string()));
        state
            .upsert_account(AccountRecord {
                id: AccountId("claude:work".to_string()),
                label: "work@example.com".to_string(),
                provider: ProviderKind::Claude,
                pinned_host: None,
                config_dir: Some("/private/provider-credentials".to_string()),
                readiness: AccountReadiness::Ready,
                usage: None,
                active_sessions: 0,
                active_frontier_sessions: 0,
                supports_images: true,
            })
            .await
            .unwrap();

        let (observed_tx, mut observed_rx) = mpsc::unbounded_channel::<Value>();
        let (server_cmd_tx, server_cmd_rx) = mpsc::unbounded_channel::<String>();
        let server_cmd_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(server_cmd_rx)));
        let (auth_tx, mut auth_rx) = mpsc::unbounded_channel::<(String, String)>();

        let mock_relay = Router::new().route(
            "/api/relay/agent/ws",
            get({
                let observed_tx = observed_tx.clone();
                let server_cmd_rx = std::sync::Arc::clone(&server_cmd_rx);
                let auth_tx = auth_tx.clone();
                move |headers: HeaderMap,
                      axum::extract::RawQuery(query): axum::extract::RawQuery,
                      ws: WebSocketUpgrade| {
                    let auth = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let _ = auth_tx.send((auth, query.unwrap_or_default()));
                    let observed_tx = observed_tx.clone();
                    let server_cmd_rx = std::sync::Arc::clone(&server_cmd_rx);
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let mut cmd_rx = server_cmd_rx.lock().await.take().unwrap();
                            loop {
                                tokio::select! {
                                    incoming = socket.recv() => {
                                        match incoming {
                                            Some(Ok(AxumWsMessage::Text(txt))) => {
                                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                                    let _ = observed_tx.send(v);
                                                }
                                            }
                                            Some(Ok(AxumWsMessage::Close(_))) | None => break,
                                            _ => {}
                                        }
                                    }
                                    cmd = cmd_rx.recv() => {
                                        match cmd {
                                            Some(text) => {
                                                if socket.send(AxumWsMessage::Text(text.into())).await.is_err() {
                                                    break;
                                                }
                                            }
                                            None => break,
                                        }
                                    }
                                }
                            }
                        })
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_relay).await;
        });

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let cfg = RelayConfig {
            relay_url: format!("http://{addr}"),
            token: "secret-relay-token".to_string(),
            host_id: "mac-relay-test".to_string(),
            host_name: "MacBook-Test".to_string(),
        };

        let relay_state = state.clone();
        let relay_handle =
            tokio::spawn(
                async move { run_relay_session(&cfg, &relay_state, &mut shutdown_rx).await },
            );

        // 1. Verify Authorization header and query string.
        let (auth_hdr, query) = tokio::time::timeout(Duration::from_secs(2), auth_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(auth_hdr, "Bearer secret-relay-token");
        assert!(query.contains("hostId=mac-relay-test"));
        assert!(query.contains("hostName=MacBook-Test"));

        // 2. Verify host_hello frame contains enrolled account and hostId.
        let hello = tokio::time::timeout(Duration::from_secs(2), observed_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hello["type"], "host_hello");
        assert_eq!(hello["hostId"], "mac-relay-test");
        assert_eq!(hello["hostName"], "MacBook-Test");
        assert_eq!(hello["version"], VERSION);
        assert_eq!(hello["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(hello["accounts"][0]["id"], "claude:work");
        assert!(hello["accounts"][0]["config_dir"].is_null());

        // 3. Emit a PoolEvent and verify pool_event forwarding.
        state.emit_event(PoolEvent::TaskRemoved {
            task_id: "task-99".to_string(),
        });
        let ev_msg = tokio::time::timeout(Duration::from_secs(2), observed_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ev_msg["type"], "pool_event");
        assert_eq!(ev_msg["hostId"], "mac-relay-test");
        assert_eq!(ev_msg["event"]["type"], "task_removed");
        assert_eq!(ev_msg["event"]["task_id"], "task-99");

        // 4. Send rpc_request -> GET /v1/snapshot and verify rpc_response.
        let rpc_get = serde_json::json!({
            "type": "rpc_request",
            "request_id": "req-1",
            "method": "GET",
            "path": "/v1/snapshot",
            "body": null
        });
        server_cmd_tx.send(rpc_get.to_string()).unwrap();

        let rpc_resp = tokio::time::timeout(Duration::from_secs(2), observed_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(rpc_resp["type"], "rpc_response");
        assert_eq!(rpc_resp["request_id"], "req-1");
        assert_eq!(rpc_resp["status"], 200);
        assert_eq!(rpc_resp["body"]["accounts"].as_array().unwrap().len(), 1);
        assert!(rpc_resp["body"]["accounts"][0]["config_dir"].is_null());

        // 5. Send rpc_request -> POST /v1/accounts/claude:work/hold with JSON body.
        let rpc_post = serde_json::json!({
            "type": "rpc_request",
            "request_id": "req-2",
            "method": "POST",
            "path": "/v1/accounts/claude:work/hold",
            "body": { "reason": "relay hold test" }
        });
        server_cmd_tx.send(rpc_post.to_string()).unwrap();

        // Drain messages until we see rpc_response for req-2 (an AccountUpdated pool_event may arrive first).
        let mut saw_rpc_2 = false;
        let mut saw_account_updated = false;
        for _ in 0..4 {
            let msg = tokio::time::timeout(Duration::from_secs(2), observed_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if msg["type"] == "rpc_response" && msg["request_id"] == "req-2" {
                assert_eq!(msg["status"], 200);
                assert_eq!(
                    msg["body"]["readiness"]["held"]["reason"],
                    "relay hold test"
                );
                saw_rpc_2 = true;
            } else if msg["type"] == "pool_event" && msg["event"]["type"] == "account_updated" {
                assert!(msg["event"]["config_dir"].is_null());
                saw_account_updated = true;
            }
            if saw_rpc_2 && saw_account_updated {
                break;
            }
        }
        assert!(saw_rpc_2, "expected rpc_response for req-2");
        assert!(saw_account_updated, "expected account_updated pool_event");

        let _ = shutdown_tx.send(true);
        let outcome = tokio::time::timeout(Duration::from_secs(2), relay_handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, RelaySessionOutcome::Shutdown);
        server_handle.abort();
    }

    #[tokio::test]
    async fn relay_returns_payment_required_on_http_402() {
        let mock_402 = Router::new().route(
            "/api/relay/agent/ws",
            get(|| async {
                (StatusCode::PAYMENT_REQUIRED, "subscription required").into_response()
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_402).await;
        });

        let state = DaemonState::new(RoutingPolicy::default(), None, None);
        let (_tx, mut rx) = watch::channel(false);
        let cfg = RelayConfig {
            relay_url: format!("http://{addr}"),
            token: "tok".to_string(),
            host_id: "h1".to_string(),
            host_name: "h1".to_string(),
        };

        let outcome = run_relay_session(&cfg, &state, &mut rx).await;
        assert_eq!(outcome, RelaySessionOutcome::PaymentRequired);
        server_handle.abort();
    }
}
