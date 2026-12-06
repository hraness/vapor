//! Confirm a managed Codex work login through its local profile manager.
use crate::DaemonState;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, ImportAccountsResponse, PoolEvent, ProviderKind,
};
use vapor_providers::{managed_codex, onboarding::LocalAccountInventory};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {}

type Failure = (StatusCode, &'static str);

fn enrolled(row: Option<&AccountRecord>, state: &DaemonState) -> Result<(), Failure> {
    let row = row
        .filter(|r| {
            r.provider == ProviderKind::Codex
                && r.config_dir.is_none()
                && crate::trail::local_enrollment(r, state.host_id())
        })
        .ok_or((StatusCode::NOT_FOUND, "Local managed account not found"))?;
    if row.active_sessions != 0
        || matches!(
            row.readiness,
            AccountReadiness::Held { .. } | AccountReadiness::SignedOut
        )
    {
        return Err((
            StatusCode::CONFLICT,
            "Account is paused, signed out, or in use",
        ));
    }
    Ok(())
}

pub(crate) async fn qualify(
    State(state): State<DaemonState>,
    Path(id): Path<String>,
    Json(_): Json<Request>,
) -> Result<Json<ImportAccountsResponse>, Failure> {
    static WORKER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let key = id
        .strip_prefix(managed_codex::PREFIX)
        .filter(|key| managed_codex::valid_key(key))
        .ok_or((
            StatusCode::BAD_REQUEST,
            "Select a managed Codex work account",
        ))?
        .to_owned();
    let id = AccountId(id);
    let _permit = WORKER
        .try_acquire()
        .map_err(|_| (StatusCode::CONFLICT, "Another account check is running"))?;
    enrolled(state.ledger().read().await.get_account(&id), &state)?;
    let home = state.effective_home_dir();
    let seat = crate::blocking::run(move || managed_codex::qualify(&home, &key)).await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Profile manager unavailable"))?
        .map_err(|_| (StatusCode::CONFLICT, "The profile manager could not verify this account. Sync accounts to check its status."))?;
    if format!("{}{}", managed_codex::PREFIX, seat.profile_key) != id.0 {
        return Err((
            StatusCode::BAD_GATEWAY,
            "Profile manager returned another account",
        ));
    }
    let conflict = match seat.reason.as_str() {
        "ready" | "quota_limited" | "reserve_held" => None,
        "other_machine" => Some("This work account is assigned to another machine"),
        "busy" => Some("This work account is in use"),
        "needs_reconciliation" => Some("The profile manager must reconcile the last session"),
        _ => Some("The profile manager could not verify this login"),
    };
    let mut inventory = LocalAccountInventory::default();
    inventory.add_managed(seat);
    let applied = {
        let mut ledger = state.ledger().write().await;
        enrolled(ledger.get_account(&id), &state)?;
        inventory.apply(&mut ledger)
    };
    if !applied.changed.is_empty() {
        state.persist().await.map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save account status",
            )
        })?;
        for row in applied.changed {
            state.emit_event(PoolEvent::AccountUpdated(row));
        }
    }
    if let Some(message) = conflict {
        return Err((StatusCode::CONFLICT, message));
    }
    Ok(Json(applied.response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn verification_is_local_and_requires_an_enrolled_work_account() {
        let state = DaemonState::new(Default::default(), None, None);
        for (router, id, status) in [
            (
                crate::http::relay_router(state.clone()),
                "codex:default".to_owned(),
                StatusCode::NOT_FOUND,
            ),
            (
                crate::http::router(state.clone()),
                "codex:default".to_owned(),
                StatusCode::BAD_REQUEST,
            ),
            (
                crate::http::router(state),
                format!("codex:managed:{}", "a".repeat(64)),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let request = Request::post(format!("/v1/accounts/{id}/qualify"))
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap();
            assert_eq!(router.oneshot(request).await.unwrap().status(), status);
        }
    }
}
