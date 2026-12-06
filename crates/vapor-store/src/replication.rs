//! Bounded sync batches shared by the desktop daemon and paired-device replicas.
//! Callers commit pulled changes before advancing the SQLite watermark.
use crate::VaporStore;
use serde::{Deserialize, Serialize};
use vapor_proto::{SyncChange, SyncPullResponse, SyncPushRequest, SyncPushResponse};

/// A credentialed transport bound to one configured relay origin.
pub trait ReplicaTransport: Sync {
    fn call(
        &self,
        method: &str,
        path: &str,
        body: Vec<u8>,
        mime: &str,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send;
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ExchangePage {
    pub device: String,
    pub changes: Vec<SyncChange>,
    pub more: bool,
    pub write_error: Option<String>,
}

fn icon_digest(value: &serde_json::Value) -> Option<&str> {
    value
        .pointer("/facets/session-art/icon_sha256")?
        .as_str()
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}
const MAX_PUSH: usize = 1024 * 1024;

fn make_push(db: &VaporStore, device: &str, cursor: i64) -> Result<SyncPushRequest, String> {
    pack_push(db, device, cursor, db.pending_outbox_ops(40)?)
}

fn pack_push(
    db: &VaporStore,
    device: &str,
    cursor: i64,
    candidates: Vec<vapor_proto::SyncOp>,
) -> Result<SyncPushRequest, String> {
    let mut request = SyncPushRequest {
        device_id: device.into(),
        watermark_seq: cursor,
        ops: vec![],
    };
    let mut bytes = serde_json::to_vec(&request)
        .map_err(|e| e.to_string())?
        .len();
    for mut op in candidates {
        if !crate::sync_blobs::externalize(db, &mut op, crate::now_ms_system() / 1000)? {
            db.defer_oversize_op(op.local_seq)?;
            continue;
        }
        let delta = serde_json::to_vec(&op).map_err(|e| e.to_string())?.len()
            + usize::from(!request.ops.is_empty());
        if bytes + delta > MAX_PUSH {
            if request.ops.is_empty() {
                db.defer_oversize_op(op.local_seq)?;
                continue;
            }
            break;
        }
        bytes += delta;
        request.ops.push(op);
    }
    Ok(request)
}

async fn push(
    client: &impl ReplicaTransport,
    db: &VaporStore,
    device: &str,
    cursor: i64,
) -> Result<(), String> {
    let request = make_push(db, device, cursor)?;
    let Some(last) = request.ops.last().map(|op| op.local_seq) else {
        return Ok(());
    };
    let mut uploads = std::collections::BTreeSet::new();
    for op in &request.ops {
        if let Some(sha) = icon_digest(&op.envelope) {
            uploads.insert(sha.to_owned());
        }
        for reference in crate::sync_blobs::column_refs(&op.envelope)? {
            uploads.insert(reference.sha256);
        }
    }
    for sha in uploads {
        let blob = db.get_blob(&sha)?.ok_or("missing outgoing blob")?;
        client
            .call(
                "PUT",
                &format!("/api/relay/v1/blobs/{sha}"),
                blob.data,
                &blob.mime,
            )
            .await?;
    }
    let raw = serde_json::to_vec(&request).map_err(|e| e.to_string())?;
    let ack = client
        .call("POST", "/api/relay/v1/sync/push", raw, "application/json")
        .await?;
    let ack: SyncPushResponse = serde_json::from_slice(&ack).map_err(|e| e.to_string())?;
    if ack.rejected_quota {
        return Err("relay sync quota reached".into());
    }
    if ack.accepted > request.ops.len() || ack.server_seq < cursor {
        return Err("invalid relay acknowledgement".into());
    }
    db.ack_pushed_ops(last)?;
    Ok(())
}

pub async fn exchange(
    client: &impl ReplicaTransport,
    db: &VaporStore,
    device: &str,
    pull: bool,
    send: bool,
) -> Result<ExchangePage, String> {
    let cursor = db.sync_watermark_seq()?;
    let write_error = if send {
        push(client, db, device, cursor).await.err()
    } else {
        None
    };
    if pull {
        let mut limit = 40usize;
        let page: SyncPullResponse = loop {
            match client
                .call(
                    "GET",
                    &format!("/api/relay/v1/sync/pull?sinceSeq={cursor}&limit={limit}"),
                    Vec::new(),
                    "application/json",
                )
                .await
            {
                Ok(data) => break serde_json::from_slice(&data).map_err(|e| e.to_string())?,
                Err(message) if message == "sync response exceeded limit" && limit > 1 => {
                    limit = limit.div_ceil(2);
                }
                Err(message) => return Err(message),
            }
        };
        if page.head_seq < cursor
            || page.watermark_seq > page.head_seq
            || page.changes.len() > limit
            || (page.changes.is_empty() && page.head_seq > cursor)
        {
            return Err("invalid sync page bounds".into());
        }
        let mut seq = cursor;
        for ch in &page.changes {
            if ch.server_seq <= seq
                || ch.server_seq > page.head_seq
                || ch.hlc.parse_parts().is_none()
            {
                return Err("invalid ordered sync page".into());
            }
            seq = ch.server_seq;
            let mut refs = crate::sync_blobs::column_refs(&ch.envelope)?
                .into_iter()
                .map(|r| (r.sha256, r.mime, Some(r.bytes)))
                .collect::<Vec<_>>();
            if let Some(icon) = icon_digest(&ch.envelope) {
                refs.push((icon.into(), "image/png".into(), None));
            }
            for (sha, mime, len) in refs {
                if db.get_blob(&sha)?.is_some() {
                    continue;
                }
                let bytes = client
                    .call(
                        "GET",
                        &format!("/api/relay/v1/blobs/{sha}"),
                        Vec::new(),
                        "application/octet-stream",
                    )
                    .await?;
                use sha2::{Digest, Sha256};
                if len.is_some_and(|len| len != bytes.len())
                    || crate::hex_encode(&Sha256::digest(&bytes)) != sha
                {
                    return Err("relay blob failed integrity check".into());
                }
                db.put_blob(&mime, &bytes, crate::now_ms_system() / 1000)?;
            }
        }
        if !page.changes.is_empty() {
            return Ok(ExchangePage {
                device: device.to_owned(),
                more: seq < page.head_seq,
                changes: page.changes,
                write_error,
            });
        }
    }
    Ok(ExchangePage {
        device: device.to_owned(),
        more: false,
        changes: vec![],
        write_error,
    })
}

impl VaporStore {
    /// Last successful authenticated sync and local pending edits, including deferred writes.
    pub fn paired_replica_status(&self) -> Result<(u64, usize), String> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let rows = guard.conn.query(
            "SELECT COALESCE((SELECT value FROM _vapor_meta WHERE key='paired_last_sync'), '0'),
                    (SELECT COUNT(*) FROM _vapor_outbox)",
            &[],
        )?;
        let row = rows.first().ok_or("missing paired replica status")?;
        let confirmed = row
            .get_string(0)
            .parse()
            .map_err(|_| "invalid last sync timestamp")?;
        Ok((confirmed, row.get_i64(1) as usize))
    }

    pub fn paired_generation(&self) -> Result<i64, String> {
        let db = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        read_generation(&db.conn)
    }

    pub fn suspend_paired_sync(&self) -> Result<(), String> {
        let db = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        db.conn.with_tx(|conn| {
            let next = read_generation(conn)?.checked_add(1).ok_or("paired generation exhausted")?;
            conn.execute("INSERT OR REPLACE INTO _vapor_meta(key,value) VALUES('paired_generation',?1),('paired_last_sync','0')",
                &[crate::SqlVal::from(next.to_string())])?;
            Ok(())
        })
    }

    /// Setting the receipt is conditional across every connection to this SQLite file.
    pub fn confirm_paired_sync(&self, generation: i64, time: u64) -> Result<(), String> {
        let db = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        db.conn.with_tx(|conn| {
            if read_generation(conn)? != generation {
                return Err("Paired access changed during sync".into());
            }
            conn.execute(
                "INSERT OR REPLACE INTO _vapor_meta(key,value) VALUES('paired_last_sync',?1)",
                &[crate::SqlVal::from(time.to_string())],
            )?;
            Ok(())
        })
    }
}

fn read_generation(conn: &crate::SqliteConn) -> Result<i64, String> {
    conn.query(
        "SELECT value FROM _vapor_meta WHERE key='paired_generation'",
        &[],
    )?
    .first()
    .map(|row| {
        row.get_string(0)
            .parse()
            .map_err(|_| "invalid paired generation".to_string())
    })
    .transpose()
    .map(|value| value.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn pack_actual_bytes_and_externalize_large_fields() {
        let db = VaporStore::open_in_memory("pack").unwrap();
        // Populate ordinary SQLite/outbox rows, then exercise the byte packer with synthetic
        // transport-sized envelopes. Full-text indexing is covered by the store suite.
        for i in 0..20 {
            db.forum_post("p", None, "topic", "author", &i.to_string(), 1)
                .unwrap();
        }
        let mut ops = db.pending_outbox_ops(40).unwrap();
        assert_eq!(ops.len(), 40);
        let part = json!("x".repeat(7800));
        for op in &mut ops {
            for field in ["project", "body", "summary", "title"] {
                op.envelope[field] = part.clone();
                op.changed_cols.insert(field.into(), part.clone());
            }
        }
        let req = pack_push(&db, "test", 0, ops).unwrap();
        assert!(serde_json::to_vec(&req).unwrap().len() <= MAX_PUSH);
        assert!(!req.ops.is_empty() && req.ops.len() < 40);
        db.ack_pushed_ops(req.ops.last().unwrap().local_seq)
            .unwrap();
        assert!(db.outbox_len().unwrap() > 0);
        let tiny = VaporStore::open_in_memory("blob").unwrap();
        let body = "large JSON ".repeat(2000);
        tiny.forum_post("p", None, "topic", "author", &body, 1)
            .unwrap();
        let req = make_push(&tiny, "device", 0).unwrap();
        let post = req.ops.iter().find(|op| op.table == "posts").unwrap();
        let reference = crate::sync_blobs::JsonBlob::from_value(&post.envelope["body"])
            .unwrap()
            .unwrap();
        let blob = tiny.get_blob(&reference.sha256).unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<String>(&blob.data).unwrap(), body);
        assert_eq!(post.changed_cols["body"], post.envelope["body"]);
    }
}
