//! Materialize a full relay row while retaining newer unpushed local columns.
use super::{HlcStamp, SqlVal, SqliteConn, SyncChange, Value};

pub(super) fn merge(conn: &SqliteConn, incoming: &SyncChange) -> Result<SyncChange, String> {
    let params = [
        SqlVal::from(incoming.table.as_str()),
        SqlVal::from(incoming.pk.as_str()),
    ];
    let fields = conn.query(
        "SELECT field,value_json,stamp FROM _vapor_forum_fields WHERE table_name=?1 AND pk=?2",
        &params,
    )?;
    let mut change = incoming.clone();
    let remote = change
        .envelope
        .as_object_mut()
        .ok_or("invalid Forum envelope")?;
    remote.remove("_col_hlcs");
    if remote.get("id").and_then(Value::as_str) != Some(&incoming.pk) {
        return Err("Forum key mismatch".into());
    }
    let local_fence = fields
        .iter()
        .find(|row| row.get_string(0) == "fence")
        .and_then(|row| row.get_string(1).parse::<i64>().ok())
        .unwrap_or(0);
    for field in fields {
        let key = field.get_string(0);
        let value: Value = serde_json::from_str(&field.get_string(1)).map_err(|e| e.to_string())?;
        let local = HlcStamp(field.get_string(2));
        let stamp = incoming.col_hlcs.get(&key).unwrap_or(&incoming.hlc);
        let fenced =
            incoming.table == "tasks" && matches!(key.as_str(), "fence" | "assignee" | "status");
        let prefer_local = if fenced && local_fence != incoming.fence {
            local_fence > incoming.fence
        } else {
            local > *stamp
                || (local == *stamp
                    && remote
                        .get(&key)
                        .is_none_or(|v| field.get_string(1).as_bytes() > v.to_string().as_bytes()))
        };
        if prefer_local {
            remote.insert(key.clone(), value);
            change.col_hlcs.insert(key, local.clone());
            change.hlc = change.hlc.max(local);
        }
    }
    change.fence = incoming.fence.max(local_fence);
    for (key, value) in remote.iter().filter(|(k, _)| !k.starts_with('_')) {
        let stamp = change.col_hlcs.get(key).unwrap_or(&incoming.hlc);
        conn.execute("INSERT INTO _vapor_forum_fields(table_name,pk,field,value_json,stamp) VALUES(?1,?2,?3,?4,?5)
            ON CONFLICT(table_name,pk,field) DO UPDATE SET value_json=excluded.value_json,stamp=excluded.stamp",
            &[params[0].clone(),params[1].clone(),SqlVal::from(key.as_str()),SqlVal::from(value.to_string()),SqlVal::from(stamp.as_str())])?;
    }
    Ok(change)
}
