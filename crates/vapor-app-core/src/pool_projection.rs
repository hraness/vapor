//! Stateless pool event projection for native clients and in-process Rust surfaces.
use vapor_proto::{AccountId, AccountReadiness, AccountRecord, HostId, PoolEvent, PoolSnapshot};

/// The relay stamps its originating host on the same flat object as the event.
pub fn decode(raw: &str, selected: Option<HostId>) -> Result<(PoolEvent, Option<HostId>), String> {
    let value: serde_json::Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    decode_value(value, selected)
}

pub fn decode_value(
    value: serde_json::Value,
    selected: Option<HostId>,
) -> Result<(PoolEvent, Option<HostId>), String> {
    let origin: Option<HostId> = value
        .get("host_id")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| e.to_string())?
        .flatten();
    if let (Some(selected), Some(origin)) = (&selected, &origin)
        && selected != origin
    {
        return Err("pool event origin differs from the selected host".into());
    }
    let event = serde_json::from_value(value).map_err(|e| e.to_string())?;
    Ok((event, selected.or(origin)))
}

fn account_mut<'a>(
    snapshot: &'a mut PoolSnapshot,
    id: &AccountId,
    host: Option<&HostId>,
) -> Option<&'a mut AccountRecord> {
    snapshot.accounts.iter_mut().find(|row| {
        row.id == *id
            && host.is_none_or(|h| row.host_id.as_ref().or(row.pinned_host.as_ref()) == Some(h))
    })
}

pub fn apply(
    snapshot: &mut PoolSnapshot,
    event: PoolEvent,
    host: Option<&HostId>,
) -> Result<(), String> {
    match event {
        PoolEvent::Snapshot(mut next) => {
            if let Some(host) = host {
                if next
                    .accounts
                    .iter()
                    .any(|row| row.host_id.as_ref().is_some_and(|id| id != host))
                    || next.leases.iter().any(|row| &row.host_id != host)
                {
                    return Err("snapshot contains rows from another host".into());
                }
                for row in &mut next.accounts {
                    row.host_id = Some(host.clone());
                }
                snapshot
                    .accounts
                    .retain(|row| row.host_id.as_ref().or(row.pinned_host.as_ref()) != Some(host));
                snapshot.accounts.extend(next.accounts);
                snapshot.leases.retain(|row| &row.host_id != host);
                snapshot.leases.extend(next.leases);
                snapshot.generated_at_secs = snapshot.generated_at_secs.max(next.generated_at_secs);
                snapshot.metadata.extend(next.metadata);
            } else {
                *snapshot = next;
            }
        }
        PoolEvent::AccountUpdated(mut next) => {
            if next.host_id.is_none() {
                next.host_id = host.cloned();
            }
            let identity = next.host_id.as_ref().or(next.pinned_host.as_ref());
            if let Some(row) = snapshot.accounts.iter_mut().find(|row| {
                row.id == next.id && row.host_id.as_ref().or(row.pinned_host.as_ref()) == identity
            }) {
                *row = next;
            } else {
                snapshot.accounts.push(next);
            }
        }
        PoolEvent::LeaseAcquired(next) => {
            if let Some(row) = snapshot
                .leases
                .iter_mut()
                .find(|row| row.token == next.token && row.host_id == next.host_id)
            {
                *row = next;
            } else {
                snapshot.leases.push(next);
            }
        }
        PoolEvent::LeaseReleased { token, session_id } => {
            snapshot.leases.retain(|row| {
                row.token != token
                    || row.session_id != session_id
                    || host.is_some_and(|h| h != &row.host_id)
            });
        }
        PoolEvent::UsageObserved {
            account_id, usage, ..
        } => {
            if let Some(account) = account_mut(snapshot, &account_id, host) {
                account.usage = Some(usage);
            }
        }
        PoolEvent::LimitHit {
            account_id, reason, ..
        } => {
            if let Some(account) = account_mut(snapshot, &account_id, host) {
                let resets_at_secs = match &account.readiness {
                    AccountReadiness::Limited { resets_at_secs, .. } => *resets_at_secs,
                    _ => account
                        .usage
                        .as_ref()
                        .and_then(|u| u.five_hour.as_ref()?.resets_at_secs),
                };
                account.readiness = AccountReadiness::Limited {
                    resets_at_secs,
                    reason,
                };
            }
        }
        _ => {}
    }
    Ok(())
}

/// Task rows and pool snapshots are refreshed independently by each surface session.
pub fn is_task_event(event: &PoolEvent) -> bool {
    matches!(
        event,
        PoolEvent::TaskUpdated(_) | PoolEvent::TaskRemoved { .. }
    )
}

/// Applies only the addressed task identity, including the authenticated host partition.
pub fn apply_tasks(
    rows: &mut Vec<vapor_proto::TaskRecord>,
    event: PoolEvent,
    host: Option<&HostId>,
) -> Result<(), String> {
    match event {
        PoolEvent::TaskUpdated(mut task) => {
            if host.is_some() && task.host_id.as_ref().is_some_and(|id| Some(id) != host) {
                return Err("task event contains a different host".into());
            }
            if task.host_id.is_none() {
                task.host_id = host.cloned();
            }
            if let Some(current) = rows
                .iter_mut()
                .find(|row| row.id == task.id && row.host_id == task.host_id)
            {
                *current = task;
            } else {
                rows.push(task);
            }
        }
        PoolEvent::TaskRemoved { task_id } => rows.retain(|row| {
            row.id != task_id || host.is_some_and(|h| row.host_id.as_ref() != Some(h))
        }),
        _ => {}
    }
    Ok(())
}
