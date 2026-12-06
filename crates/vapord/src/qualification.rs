//! Confirm a managed Codex work login through its local profile manager.
use crate::DaemonState;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use std::io;
use vapor_core::PoolLedger;
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, ImportAccountsResponse, ProviderKind,
};
use vapor_providers::{
    managed_codex,
    onboarding::{AppliedImport, LocalAccountInventory, Reconcile},
};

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

pub(crate) fn apply_inventory(
    inventory: LocalAccountInventory,
    ledger: &mut PoolLedger,
    state: &DaemonState,
    scope: Reconcile<'_>,
) -> io::Result<AppliedImport> {
    if let Reconcile::Qualify(id) = scope {
        enrolled(ledger.get_account(id), state).map_err(|(code, message)| {
            let kind = if code == StatusCode::NOT_FOUND {
                io::ErrorKind::NotFound
            } else {
                io::ErrorKind::WouldBlock
            };
            io::Error::new(kind, message)
        })?;
    }
    Ok(inventory.reconcile(ledger, scope, |row| {
        crate::trail::local_enrollment(row, state.host_id())
    }))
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
    let manager_home = home.clone();
    let seat = crate::blocking::run(move || managed_codex::qualify(&manager_home, &key)).await
        .map_err(|_| (StatusCode::SERVICE_UNAVAILABLE, "Profile manager unavailable"))?
        .map_err(|_| (StatusCode::CONFLICT, "The profile manager could not verify this account. Sync accounts to check its status."))?;
    if format!("{}{}", managed_codex::PREFIX, seat.profile_key) != id.0 {
        return Err((
            StatusCode::BAD_GATEWAY,
            "Profile manager returned another account",
        ));
    }
    let (response, _) = state
        .reconcile_local_accounts(&home, Reconcile::Qualify(&id))
        .await
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => (StatusCode::NOT_FOUND, "Local managed account not found"),
            io::ErrorKind::WouldBlock => (
                StatusCode::CONFLICT,
                "Account is paused, signed out, or in use",
            ),
            _ => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not reconcile local account inventory",
            ),
        })?;
    let receipt = response.inventory.first().ok_or((
        StatusCode::CONFLICT,
        "The work account is no longer declared by the profile manager",
    ))?;
    let failure = match receipt.reason.as_deref() {
        None | Some("duplicate" | "quota_limited" | "reserve_held") => None,
        Some("other_machine") => Some("This work account is assigned to another machine"),
        Some("busy") => Some("This work account is in use"),
        Some("needs_reconciliation") => Some("The profile manager must reconcile the last session"),
        Some(_) => Some("The profile manager could not verify this login"),
    };
    if let Some(message) = failure {
        return Err((StatusCode::CONFLICT, message));
    }
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[test]
    fn fresh_qualification_compares_enrolled_peers_and_rechecks_placement_removal_and_holds() {
        use vapor_proto::{HostId, ImportStatus};
        use vapor_providers::onboarding::{ManagedCandidate, managed_readiness};
        let host = HostId("device-key".into());
        let state = DaemonState::new(Default::default(), None, None).with_host_id(host.clone());
        let mut ledger = PoolLedger::new();
        let key = "c".repeat(64);
        let target = AccountId(format!("{}{key}", managed_codex::PREFIX));
        let native: AccountRecord = serde_json::from_value(serde_json::json!({
            "id":"codex:default","provider":"codex","label":"My seat","config_dir":"/fixture/native","readiness":"ready",
            "active_sessions":0,"active_frontier_sessions":0,"supports_images":true
        })).unwrap();
        let mut managed = native.clone();
        managed.id = target.clone();
        managed.config_dir = None;
        managed.host_id = Some(host.clone());
        managed.pinned_host = Some(HostId(crate::state::local_hostname()));
        managed.label = "My work seat".into();
        managed.readiness = managed_readiness(false, "qualification_expired");
        ledger.upsert_account(native.clone());
        ledger.upsert_account(managed.clone());
        let scan = |peer: Option<&str>| {
            let mut inv = LocalAccountInventory::default();
            inv.add_native(native.clone(), peer.map(|s| s.repeat(64)), false);
            inv.add_managed(ManagedCandidate {
                profile_key: key.clone(),
                label: "fixture@example.test".into(),
                ready: true,
                reason: "ready".into(),
                identity: Some("a".repeat(64)),
            });
            // A concurrent removal cannot be undone by an existing-account scan.
            let mut removed = native.clone();
            removed.id = AccountId("codex:detached".into());
            removed.config_dir = Some("/fixture/detached".into());
            inv.add_native(removed, None, true);
            inv
        };
        let qualify = |l: &mut PoolLedger, peer| {
            apply_inventory(scan(peer), l, &state, Reconcile::Qualify(&target))
        };
        for _ in 0..2 {
            let checked = qualify(&mut ledger, Some("a")).unwrap();
            assert_eq!(checked.response.inventory.len(), 1);
            assert_eq!(checked.response.inventory[0].status, ImportStatus::Alias);
            assert_eq!(
                checked.response.inventory[0].account_id.as_ref(),
                Some(&native.id)
            );
            assert_eq!(checked.response.skipped, vec![target.clone()]);
            assert_eq!(
                ledger
                    .accounts()
                    .filter(|r| r.readiness == AccountReadiness::Ready)
                    .count(),
                1
            );
            assert_eq!(ledger.accounts().count(), 2);
        }
        // The periodic admission path also requires a full peer comparison before promotion.
        let pending =
            apply_inventory(scan(None), &mut ledger, &state, Reconcile::Enrolled).unwrap();
        assert!(pending.changed.is_empty());
        assert!(matches!(
            ledger.get_account(&target).unwrap().readiness,
            AccountReadiness::Limited { .. }
        ));
        let confirmed = qualify(&mut ledger, Some("b")).unwrap();
        assert_eq!(
            confirmed.response.inventory[0].status,
            ImportStatus::Existing
        );
        assert_eq!(
            ledger.get_account(&target).unwrap().readiness,
            AccountReadiness::Ready
        );
        let mut edited = ledger.get_account(&target).unwrap().clone();
        assert_eq!(edited.label, managed.label);
        edited.pinned_host = Some(HostId("different-machine".into()));
        ledger.upsert_account(edited.clone());
        assert!(
            matches!(qualify(&mut ledger,Some("b")),Err(e) if e.kind()==io::ErrorKind::NotFound)
        );
        edited.pinned_host = Some(HostId("local".into()));
        edited.readiness = AccountReadiness::Held {
            reason: "operator".into(),
        };
        ledger.upsert_account(edited.clone());
        assert!(
            matches!(qualify(&mut ledger,Some("b")),Err(e) if e.kind()==io::ErrorKind::WouldBlock)
        );
        assert_eq!(ledger.get_account(&target), Some(&edited));
        ledger.remove_account(&target, false).unwrap();
        assert!(
            matches!(qualify(&mut ledger,Some("a")),Err(e) if e.kind()==io::ErrorKind::NotFound)
        );
        assert_eq!(ledger.accounts().count(), 1);
    }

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
