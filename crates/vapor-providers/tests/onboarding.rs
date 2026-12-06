use vapor_core::PoolLedger;
use vapor_proto::{AccountId, AccountReadiness, AccountRecord, ProviderKind};
use vapor_providers::onboarding::{LocalAccountInventory, ManagedCandidate};

fn seat(digit: char, identity: char, ready: bool) -> ManagedCandidate {
    ManagedCandidate {
        profile_key: digit.to_string().repeat(64),
        label: format!("{digit}@example.test"),
        identity: Some(identity.to_string().repeat(64)),
        ready,
        reason: if ready { "ready" } else { "other_machine" }.into(),
    }
}

fn local() -> AccountRecord {
    AccountRecord {
        id: AccountId("codex:default".into()),
        label: "Codex (default)".into(),
        provider: ProviderKind::Codex,
        host_id: None,
        pinned_host: None,
        config_dir: Some("/home/owner/.codex".into()),
        readiness: AccountReadiness::Ready,
        usage: None,
        active_sessions: 0,
        active_frontier_sessions: 0,
        supports_images: true,
        facets: Default::default(),
    }
}

#[test]
fn verified_aliases_do_not_create_capacity_and_repeat_import_preserves_owner_hold() {
    let mut ledger = PoolLedger::new();
    let mut old = local();
    old.readiness = AccountReadiness::Held {
        reason: "my hold".into(),
    };
    ledger.upsert_account(old.clone());
    let discover = || {
        let mut inventory = LocalAccountInventory::default();
        inventory.add_native(local(), Some("a".repeat(64)), false);
        inventory.add_managed(seat('1', 'a', true));
        inventory.add_managed(seat('2', 'b', false));
        inventory
    };
    let result = discover().apply(&mut ledger);
    assert_eq!(result.response.imported.len(), 1);
    assert_eq!(result.response.inventory.len(), 3);
    assert_eq!(
        serde_json::to_value(&result.response.inventory)
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["status"] == "alias")
            .count(),
        1
    );
    assert_eq!(ledger.accounts().count(), 2);
    assert_eq!(ledger.get_account(&old.id).unwrap(), &old);
    let repeat = discover().apply(&mut ledger);
    assert!(repeat.changed.is_empty());
    assert!(repeat.response.imported.is_empty());
    assert_eq!(ledger.accounts().count(), 2);
}

#[test]
fn managed_eligibility_recovers_without_overwriting_manual_holds() {
    let mut ledger = PoolLedger::new();
    let sync = |ledger: &mut PoolLedger, ready| {
        let mut inv = LocalAccountInventory::default();
        inv.add_managed(seat('c', 'd', ready));
        inv.apply(ledger)
    };
    let first = sync(&mut ledger, false);
    let id = first.response.imported[0].id.clone();
    assert!(first.response.imported[0].config_dir.is_none());
    assert!(matches!(
        first.response.imported[0].readiness,
        AccountReadiness::Limited { .. }
    ));
    assert_eq!(sync(&mut ledger, true).changed.len(), 1);
    assert_eq!(
        ledger.get_account(&id).unwrap().readiness,
        AccountReadiness::Ready
    );
    let held = AccountReadiness::Held {
        reason: "owner paused".into(),
    };
    ledger.set_account_readiness(&id, held.clone());
    assert!(sync(&mut ledger, false).changed.is_empty());
    assert_eq!(ledger.get_account(&id).unwrap().readiness, held);
}

#[test]
fn a_shared_email_is_not_a_seat_identity_and_opaque_keys_are_validated() {
    let mut inventory = LocalAccountInventory::default();
    let mut same_label = local();
    same_label.label = "a@example.test".into();
    inventory.add_native(same_label, Some("1".repeat(64)), false);
    let mut managed = seat('a', '2', true);
    managed.label = "a@example.test".into();
    inventory.add_managed(managed);
    let mut invalid = seat('c', 'd', true);
    invalid.profile_key = "../../bad".into();
    inventory.add_managed(invalid);
    let mut ledger = PoolLedger::new();
    let result = inventory.apply(&mut ledger);
    assert_eq!(ledger.accounts().count(), 2);
    assert_eq!(result.response.imported.len(), 2);
    assert!(result.response.inventory.iter().any(
        |row| row.account_id.is_none() && row.status == vapor_proto::ImportStatus::Unavailable
    ));
}

#[test]
fn manual_enrollment_keeps_its_name_meter_and_hold() {
    let mut ledger = PoolLedger::new();
    let mut prior = local();
    prior.id = AccountId("custom-id".into());
    prior.usage = Some(vapor_proto::UsageSnapshot {
        observed_at_secs: 123,
        ..Default::default()
    });
    prior.readiness = AccountReadiness::Held {
        reason: "paused".into(),
    };
    ledger.upsert_account(prior.clone());
    let mut native = local();
    native.label = "user@example.test".into();
    let mut inv = LocalAccountInventory::default();
    inv.add_native(native, None, false);
    let res = inv.apply(&mut ledger);
    assert!(res.response.imported.is_empty());
    assert!(res.changed.is_empty());
    assert_eq!(ledger.get_account(&prior.id), Some(&prior));
}

#[test]
fn legacy_work_and_personal_aliases_keep_history_and_cannot_double_the_pool() {
    use std::path::Path;
    let mut ledger = PoolLedger::new();
    let key = "a".repeat(64);
    let mut legacy = local();
    legacy.id = AccountId("old".into());
    legacy.config_dir = Some(format!("/test/codex-profiles/{key}/home"));
    let mut personal = legacy.clone();
    personal.id = AccountId("old-personal".into());
    personal.config_dir = Some(format!("/test/codex-personal/{key}/home"));
    let mut held = personal.clone();
    held.id = AccountId("old-hold".into());
    held.readiness = AccountReadiness::Held {
        reason: "owner paused".into(),
    };
    let rows = vec![legacy.clone(), personal.clone(), held.clone()];
    for row in &rows {
        ledger.upsert_account(row.clone());
    }
    let mut inv = LocalAccountInventory::default();
    inv.collect_managed_aliases(Path::new("/test"), &rows);
    inv.add_managed(seat('a', 'b', true));
    let res = inv.apply(&mut ledger);
    assert_eq!(res.response.imported.len(), 1);
    assert_eq!(
        ledger
            .accounts()
            .filter(|a| a.readiness == AccountReadiness::Ready)
            .count(),
        1
    );
    assert_eq!(ledger.get_account(&held.id), Some(&held));
    assert_eq!(
        res.response
            .inventory
            .iter()
            .filter(|r| r.status == vapor_proto::ImportStatus::Alias)
            .count(),
        3
    );
}

#[test]
fn a_foreign_provider_with_same_path_cannot_consume_a_verified_alias() {
    let mut ledger = PoolLedger::new();
    let mut other = local();
    other.provider = ProviderKind::Claude;
    other.id = AccountId("claude:old".into());
    ledger.upsert_account(other);
    let mut inv = LocalAccountInventory::default();
    inv.add_native(local(), Some("a".repeat(64)), false);
    inv.add_managed(seat('b', 'a', true));
    let result = inv.apply(&mut ledger);
    assert_eq!(result.response.imported.len(), 1);
    assert!(
        result
            .response
            .inventory
            .iter()
            .any(|r| r.reason.as_deref() == Some("conflict"))
    );
    assert_eq!(
        ledger
            .accounts()
            .filter(|a| a.provider == ProviderKind::Codex)
            .count(),
        1
    );
}

#[test]
fn previously_enrolled_native_alias_stays_unroutable_until_new_identity_proof() {
    let mut original = local();
    original.id = AccountId("primary".into());
    let mut extra = local();
    extra.id = AccountId("second".into());
    extra.config_dir = Some("/fixture/second".into());
    let mut ledger = PoolLedger::new();
    ledger.upsert_account(original.clone());
    ledger.upsert_account(extra.clone());
    let scan = |second_key: Option<char>| {
        let mut inv = LocalAccountInventory::default();
        inv.add_native(original.clone(), Some("a".repeat(64)), false);
        inv.add_native(
            extra.clone(),
            second_key.map(|k| k.to_string().repeat(64)),
            true,
        );
        inv
    };
    assert_eq!(scan(Some('a')).apply(&mut ledger).changed.len(), 1);
    assert_eq!(ledger.get_account(&original.id), Some(&original));
    assert!(matches!(
        ledger.get_account(&extra.id).unwrap().readiness,
        AccountReadiness::Limited { .. }
    ));
    assert!(scan(Some('a')).apply(&mut ledger).changed.is_empty());
    assert!(scan(None).apply(&mut ledger).changed.is_empty());
    assert_eq!(scan(Some('b')).apply(&mut ledger).changed.len(), 1);
    assert_eq!(ledger.get_account(&extra.id), Some(&extra));
}

#[test]
fn absent_declarations_are_disabled_without_touching_held_or_remote_enrollments() {
    let home = std::env::temp_dir().join(format!("vapor-absent-{:032x}", rand::random::<u128>()));
    std::fs::create_dir(&home).unwrap();
    let mut ledger = PoolLedger::new();
    let mut inventory = LocalAccountInventory::default();
    for c in ['a', 'b', 'c'] {
        inventory.add_managed(seat(c, c, true));
    }
    inventory.apply(&mut ledger);
    let key = |digit: char| AccountId(format!("codex:managed:{}", digit.to_string().repeat(64)));
    let a = key('a');
    let b = key('b');
    let c = key('c');
    let hold = AccountReadiness::Held {
        reason: "owner".into(),
    };
    ledger.set_account_readiness(&b, hold.clone());
    let mut remote = ledger.get_account(&c).unwrap().clone();
    remote.host_id = Some(vapor_proto::HostId("different machine".into()));
    ledger.upsert_account(remote.clone());
    let rows = ledger.accounts().cloned().collect::<Vec<_>>();
    let missing = vapor_providers::onboarding::discover_local_inventory(&home, &rows);
    let refreshed = missing.apply(&mut ledger);
    assert_eq!(refreshed.changed.len(), 1);
    assert!(
        matches!(&ledger.get_account(&a).unwrap().readiness,AccountReadiness::Limited{reason,..} if reason=="Managed profile: unavailable")
    );
    assert_eq!(ledger.get_account(&b).unwrap().readiness, hold);
    assert_eq!(ledger.get_account(&c), Some(&remote));
    assert!(
        refreshed
            .response
            .inventory
            .iter()
            .all(|r| r.account_id.as_ref() != Some(&c))
    );
    std::fs::remove_dir(home).unwrap();
}

#[test]
fn missing_native_payer_id_holds_only_the_ambiguous_login() {
    let mut inv = LocalAccountInventory::default();
    let first = local();
    inv.add_native_with_login(
        first.clone(),
        None,
        false,
        Some("independent@example.test".into()),
    );
    let mut second = first.clone();
    second.id = AccountId("codex:second".into());
    second.config_dir = Some("/fixture/second".into());
    inv.add_native_with_login(second.clone(), None, true, Some("a@example.test".into()));
    inv.add_managed(seat('a', 'a', true));
    let mut ledger = PoolLedger::new();
    let result = inv.apply(&mut ledger);
    assert_eq!(
        ledger.get_account(&first.id).unwrap().readiness,
        AccountReadiness::Ready
    );
    assert!(matches!(
        ledger.get_account(&second.id).unwrap().readiness,
        AccountReadiness::Limited { .. }
    ));
    assert!(
        result
            .response
            .inventory
            .iter()
            .any(|r| r.account_id.as_ref() == Some(&second.id)
                && r.reason.as_deref() == Some("identity_unverified"))
    );
    assert_eq!(
        ledger
            .accounts()
            .filter(|r| r.readiness == AccountReadiness::Ready)
            .count(),
        2
    );
}
