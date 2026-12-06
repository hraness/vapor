//! Authenticated, host-selected access to the official signed package registry.
use crate::DaemonState;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    pub id: String,
    pub version: String,
    pub sha256: String,
    #[serde(default)]
    pub approve_permissions: bool,
    #[serde(default)]
    pub approval_token: Option<String>,
}
#[derive(Serialize, Deserialize)]
pub struct Request {
    pub action: String,
    pub selector: Option<Selector>,
    pub host: String,
    pub database: Option<PathBuf>,
}
#[derive(Deserialize, Default)]
struct Scope {
    #[serde(alias = "host")]
    host_id: Option<String>,
}
pub type Reply = Result<Value, (u16, String)>;

pub(crate) fn routes() -> Router<DaemonState> {
    Router::new()
        .route("/v1/registry", get(list))
        .route("/v1/registry/blobs/{file}", get(blob))
        .route("/v1/registry/{action}", post(change))
}
async fn list(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
) -> Result<Json<Value>, (StatusCode, String)> {
    exchange(state, scope, "list".into(), None).await
}
async fn blob(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
    Path(file): Path<String>,
) -> Result<Json<Value>, (StatusCode, String)> {
    let sha = file
        .strip_suffix(".vpkg")
        .filter(|s| valid_digest(s))
        .ok_or((StatusCode::BAD_REQUEST, "Invalid package digest".into()))?;
    exchange(
        state,
        scope,
        "blob".into(),
        Some(Selector {
            sha256: sha.into(),
            ..Default::default()
        }),
    )
    .await
}
async fn change(
    State(state): State<DaemonState>,
    Query(scope): Query<Scope>,
    Path(action): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, (StatusCode, String)> {
    if !matches!(action.as_str(), "preview" | "install") {
        return Err((StatusCode::NOT_FOUND, "Unknown operation".into()));
    }
    if body.len() > 4096 {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "Registry request too large".into(),
        ));
    }
    let selector: Selector = serde_json::from_slice(&body)
        .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid package selector".into()))?;
    if (action == "install"
        && (!selector.approve_permissions
            || !selector.approval_token.as_deref().is_some_and(valid_digest)))
        || (action == "preview"
            && (selector.approve_permissions || selector.approval_token.is_some()))
        || !valid_digest(&selector.sha256)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "Invalid package digest or approval".into(),
        ));
    }
    exchange(state, scope, action, Some(selector)).await
}
pub fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
async fn exchange(
    state: DaemonState,
    scope: Scope,
    action: String,
    selector: Option<Selector>,
) -> Result<Json<Value>, (StatusCode, String)> {
    if scope
        .host_id
        .as_deref()
        .is_some_and(|id| id != state.host_id().0)
    {
        return Err((StatusCode::NOT_FOUND, "Unknown host".into()));
    }
    let input = serde_json::to_string(&Request {
        action,
        selector,
        host: state.host_id().0.clone(),
        database: state.database_path(),
    })
    .map_err(|_| (StatusCode::BAD_REQUEST, "Invalid request".into()))?;
    static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let _permit = WORKERS
        .try_acquire()
        .map_err(|_| (StatusCode::TOO_MANY_REQUESTS, "Registry busy".into()))?;
    let response = crate::plugin_host::run_helper(
        Some("--registry-exchange"),
        &input,
        Duration::from_secs(45),
        None,
    )
    .await
    .map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "Registry helper unavailable".into(),
        )
    })?;
    let reply: Reply = serde_json::from_str(&response)
        .map_err(|_| (StatusCode::BAD_GATEWAY, "Invalid registry response".into()))?;
    reply.map(Json).map_err(|(status, msg)| {
        (
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
            msg,
        )
    })
}
