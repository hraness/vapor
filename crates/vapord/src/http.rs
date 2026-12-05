//! HTTP/1.1 and WebSocket API for `vapord` over TCP or Unix domain sockets.

use std::future::Future;
use std::io;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use vapor_core::RemoveAccountError;
pub use vapor_proto::HealthResponse;
use vapor_proto::{
    AccountId, AccountRecord, AcquireLeaseRequest, AttachTaskRequest, ClaimResetResponse,
    DismissTaskResponse, DispatchRequest, DispatchResponse, EmitEventRequest, FocusTaskResponse,
    HandoffReceipt, HoldAccountRequest, ImportAccountsResponse, Lease, LeaseToken, PluginInfo,
    PoolEvent, PoolSnapshot, ProjectInfo, RemoveAccountConflict, RemoveAccountResponse, TaskRecord,
};

pub use crate::state::RoutingStatus;
use crate::state::{DaemonState, DispatchError, RemoveAccountStateError};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_HOLD_REASON: &str = "held by operator";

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

/// Parses `force=true` / `force=1` from a raw URL query string.
fn parse_force_query(raw: Option<&str>) -> bool {
    let Some(query) = raw else {
        return false;
    };
    query.split('&').any(|pair| {
        let Some((key, value)) = pair.split_once('=') else {
            return false;
        };
        key == "force" && matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes")
    })
}

/// Builds the `axum::Router` exposing all `vapord` v1 HTTP and WebSocket endpoints.
pub fn router(state: DaemonState) -> Router {
    Router::new()
        .route("/v1/health", get(health))
        .route("/healthz", get(health))
        .route("/v1/snapshot", get(snapshot))
        .route("/v1/pool/snapshot", get(snapshot))
        .route("/v1/accounts", post(upsert_account))
        .route("/v1/accounts/import", post(import_accounts))
        .route("/v1/accounts/{id}", delete(remove_account))
        .route("/v1/accounts/{id}/hold", post(hold_account))
        .route("/v1/accounts/{id}/unhold", post(unhold_account))
        .route("/v1/accounts/{id}/claim-reset", post(claim_reset))
        .route("/v1/leases/acquire", post(acquire_lease))
        .route("/v1/leases/renew", post(renew_lease))
        .route("/v1/leases/release", post(release_lease))
        .route("/v1/handoffs", post(commit_handoff))
        .route("/v1/probe", post(probe_usage))
        .route("/v1/plugins", get(list_plugins))
        .route("/v1/plugins/{name}/test", post(test_plugin))
        .route("/v1/routing", get(routing_status))
        .route("/v1/dispatch", post(dispatch_task))
        .route("/v1/tasks", get(list_tasks))
        .route("/v1/tasks/{id}", get(get_task).delete(dismiss_task))
        .route("/v1/tasks/{id}/attach", post(attach_task))
        .route("/v1/tasks/{id}/focus", post(focus_task))
        .route("/v1/projects", get(list_projects))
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

async fn import_accounts(
    State(state): State<DaemonState>,
) -> Result<Json<ImportAccountsResponse>, (StatusCode, String)> {
    state
        .import_local_accounts()
        .await
        .map(Json)
        .map_err(internal_error)
}

async fn hold_account(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<AccountRecord>, (StatusCode, String)> {
    let reason = if body.trim_ascii().is_empty() {
        DEFAULT_HOLD_REASON.to_string()
    } else {
        let req: HoldAccountRequest = serde_json::from_slice(&body)
            .map_err(|err| (StatusCode::BAD_REQUEST, format!("invalid JSON body: {err}")))?;
        req.reason
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| DEFAULT_HOLD_REASON.to_string())
    };

    match state
        .hold_account(&AccountId(id.clone()), reason)
        .await
        .map_err(internal_error)?
    {
        Some(acc) => Ok(Json(acc)),
        None => Err((StatusCode::NOT_FOUND, format!("account '{id}' not found"))),
    }
}

async fn unhold_account(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<Json<AccountRecord>, (StatusCode, String)> {
    match state
        .unhold_account(&AccountId(id.clone()))
        .await
        .map_err(internal_error)?
    {
        Some(acc) => Ok(Json(acc)),
        None => Err((StatusCode::NOT_FOUND, format!("account '{id}' not found"))),
    }
}

async fn remove_account(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let force = parse_force_query(raw_query.as_deref());
    match state.remove_account(&AccountId(id.clone()), force).await {
        Ok(revoked_leases) => (
            StatusCode::OK,
            Json(RemoveAccountResponse {
                removed: true,
                revoked_leases,
            }),
        )
            .into_response(),
        Err(RemoveAccountStateError::Ledger(RemoveAccountError::NotFound)) => {
            (StatusCode::NOT_FOUND, format!("account '{id}' not found")).into_response()
        }
        Err(RemoveAccountStateError::Ledger(RemoveAccountError::ActiveSessions(n))) => (
            StatusCode::CONFLICT,
            Json(RemoveAccountConflict {
                error: "account has active sessions".to_string(),
                active_sessions: n,
            }),
        )
            .into_response(),
        Err(RemoveAccountStateError::Io(err)) => internal_error(err).into_response(),
    }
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

async fn routing_status(State(state): State<DaemonState>) -> Json<RoutingStatus> {
    Json(state.routing_status())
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

async fn dispatch_task(
    State(state): State<DaemonState>,
    Json(req): Json<DispatchRequest>,
) -> Result<Json<DispatchResponse>, (StatusCode, String)> {
    state
        .dispatch_task(req)
        .await
        .map(Json)
        .map_err(|err| match err {
            DispatchError::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg),
            DispatchError::Failed(msg) => (StatusCode::BAD_GATEWAY, msg),
        })
}

async fn list_tasks(State(state): State<DaemonState>) -> Json<Vec<TaskRecord>> {
    Json(state.list_tasks())
}

async fn get_task(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<Json<TaskRecord>, (StatusCode, String)> {
    match state.get_task(&id) {
        Some(task) => Ok(Json(task)),
        None => Err((StatusCode::NOT_FOUND, format!("task '{id}' not found"))),
    }
}

async fn attach_task(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
    Json(req): Json<AttachTaskRequest>,
) -> Result<Json<TaskRecord>, (StatusCode, String)> {
    match state.attach_task(&id, req).await.map_err(internal_error)? {
        Some(task) => Ok(Json(task)),
        None => Err((StatusCode::NOT_FOUND, format!("task '{id}' not found"))),
    }
}

async fn focus_task(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<Json<FocusTaskResponse>, (StatusCode, String)> {
    match state
        .focus_task(&id)
        .await
        .map_err(|err| (StatusCode::BAD_GATEWAY, err))?
    {
        Some(resp) => Ok(Json(resp)),
        None => Err((StatusCode::NOT_FOUND, format!("task '{id}' not found"))),
    }
}

async fn dismiss_task(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
) -> Result<Json<DismissTaskResponse>, (StatusCode, String)> {
    let dismissed = state.dismiss_task(&id).await.map_err(internal_error)?;
    if dismissed {
        Ok(Json(DismissTaskResponse { dismissed: true }))
    } else {
        Err((StatusCode::NOT_FOUND, format!("task '{id}' not found")))
    }
}

async fn list_projects(State(state): State<DaemonState>) -> Json<Vec<ProjectInfo>> {
    Json(state.list_projects().await)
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
