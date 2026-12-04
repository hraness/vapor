//! HTTP/1.1 and WebSocket API for `vapord` over TCP or Unix domain sockets.

use std::future::Future;
use std::io;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use vapor_proto::{
    AccountId, AccountRecord, AcquireLeaseRequest, ClaimResetResponse, EmitEventRequest,
    HandoffReceipt, Lease, LeaseToken, PluginInfo, PoolEvent, PoolSnapshot,
};

use crate::state::DaemonState;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Response payload for `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// Request payload for `POST /v1/leases/renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewLeaseRequest {
    pub token: LeaseToken,
    pub ttl_secs: u64,
}

/// Response payload for `POST /v1/leases/renew`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenewLeaseResponse {
    pub renewed: bool,
}

/// Request payload for `POST /v1/leases/release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseLeaseRequest {
    pub token: LeaseToken,
}

/// Response payload for `POST /v1/leases/release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseLeaseResponse {
    pub released: bool,
}

/// Builds the `axum::Router` exposing all `vapord` v1 HTTP and WebSocket endpoints.
pub fn router(state: DaemonState) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/v1/snapshot", get(snapshot))
        .route("/v1/accounts", post(upsert_account))
        .route("/v1/accounts/{id}/claim-reset", post(claim_reset))
        .route("/v1/leases/acquire", post(acquire_lease))
        .route("/v1/leases/renew", post(renew_lease))
        .route("/v1/leases/release", post(release_lease))
        .route("/v1/handoffs", post(commit_handoff))
        .route("/v1/probe", post(probe_usage))
        .route("/v1/plugins", get(list_plugins))
        .route("/v1/plugins/{name}/test", post(test_plugin))
        .route("/v1/events/emit", post(emit_event))
        .route("/v1/events", get(events_ws))
        .with_state(state)
}

/// Serves `vapord` over a bound TCP listener.
pub async fn serve_tcp(listener: tokio::net::TcpListener, state: DaemonState) -> io::Result<()> {
    axum::serve(listener, router(state)).await
}

/// Serves `vapord` over a bound TCP listener with graceful shutdown.
pub async fn serve_tcp_with_shutdown<F>(
    listener: tokio::net::TcpListener,
    state: DaemonState,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}

/// Serves `vapord` over a bound Unix domain socket listener.
#[cfg(unix)]
pub async fn serve_unix(listener: tokio::net::UnixListener, state: DaemonState) -> io::Result<()> {
    axum::serve(listener, router(state)).await
}

/// Serves `vapord` over a bound Unix domain socket listener with graceful shutdown.
#[cfg(unix)]
pub async fn serve_unix_with_shutdown<F>(
    listener: tokio::net::UnixListener,
    state: DaemonState,
    shutdown: F,
) -> io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(listener, router(state))
        .with_graceful_shutdown(shutdown)
        .await
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: VERSION.to_string(),
    })
}

async fn snapshot(State(state): State<DaemonState>) -> Json<PoolSnapshot> {
    Json(state.snapshot().await)
}

async fn upsert_account(
    State(state): State<DaemonState>,
    Json(account): Json<AccountRecord>,
) -> Result<Json<AccountRecord>, (StatusCode, String)> {
    state
        .upsert_account(account)
        .await
        .map(Json)
        .map_err(internal_error)
}

async fn acquire_lease(
    State(state): State<DaemonState>,
    Json(req): Json<AcquireLeaseRequest>,
) -> Result<Json<Option<Lease>>, (StatusCode, String)> {
    state
        .acquire_lease(req)
        .await
        .map(Json)
        .map_err(internal_error)
}

async fn renew_lease(
    State(state): State<DaemonState>,
    Json(req): Json<RenewLeaseRequest>,
) -> Result<Json<RenewLeaseResponse>, (StatusCode, String)> {
    let renewed = state
        .renew_lease(req.token, req.ttl_secs)
        .await
        .map_err(internal_error)?;
    Ok(Json(RenewLeaseResponse { renewed }))
}

async fn release_lease(
    State(state): State<DaemonState>,
    Json(req): Json<ReleaseLeaseRequest>,
) -> Result<Json<ReleaseLeaseResponse>, (StatusCode, String)> {
    let released = state
        .release_lease(req.token)
        .await
        .map_err(internal_error)?;
    Ok(Json(ReleaseLeaseResponse { released }))
}

async fn commit_handoff(
    State(state): State<DaemonState>,
    Json(receipt): Json<HandoffReceipt>,
) -> Json<HandoffReceipt> {
    state.commit_handoff(receipt.clone());
    Json(receipt)
}

async fn probe_usage(
    State(state): State<DaemonState>,
) -> Result<Json<PoolSnapshot>, (StatusCode, String)> {
    state
        .probe_local_usage()
        .await
        .map(Json)
        .map_err(internal_error)
}

async fn claim_reset(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<Json<ClaimResetResponse>, (StatusCode, String)> {
    state
        .claim_reset(&AccountId(id))
        .await
        .map(Json)
        .map_err(internal_error)
}

async fn list_plugins(State(state): State<DaemonState>) -> Json<Vec<PluginInfo>> {
    Json(state.list_plugins())
}

async fn test_plugin(
    State(state): State<DaemonState>,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .test_plugin(&name)
        .await
        .map(|output| Json(serde_json::json!({ "output": output })))
        .map_err(|err| {
            let status = if err.contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_REQUEST
            };
            (status, err)
        })
}

async fn emit_event(
    State(state): State<DaemonState>,
    Json(req): Json<EmitEventRequest>,
) -> StatusCode {
    state.emit_event(req.event);
    StatusCode::NO_CONTENT
}

async fn events_ws(ws: WebSocketUpgrade, State(state): State<DaemonState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
        .into_response()
}

async fn handle_ws(mut socket: WebSocket, state: DaemonState) {
    // Subscribe before taking the snapshot so no event between snapshot and stream is dropped.
    let mut rx = state.subscribe();

    let initial = PoolEvent::Snapshot(state.snapshot().await);
    if send_event(&mut socket, &initial).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            recv = rx.recv() => {
                match recv {
                    Ok(event) => {
                        if send_event(&mut socket, &event).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        let resync = PoolEvent::Snapshot(state.snapshot().await);
                        if send_event(&mut socket, &resync).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

async fn send_event(socket: &mut WebSocket, event: &PoolEvent) -> Result<(), ()> {
    let payload = serde_json::to_string(event).map_err(|_| ())?;
    socket
        .send(Message::Text(payload.into()))
        .await
        .map_err(|_| ())
}

fn internal_error(err: io::Error) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
}
