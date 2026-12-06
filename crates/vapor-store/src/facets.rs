//! A namespace is the unit of concurrent editing. Only its opaque entity key and JSON value
//! enter sync; provider account records, repository paths and immutable Forum posts stay separate.
use super::*;
use serde_json::json;

pub type FacetBag = BTreeMap<String, Value>;
type EntityBags = BTreeMap<String, FacetBag>;

/// Projects under the home directory use its relative suffix, so equivalent checkouts on
/// different machines share an ID. An external directory keeps its distinct identity locally.
pub fn project_id(path: &Path, home: &Path) -> String {
    let (domain, identity) = match path.strip_prefix(home) {
        Ok(relative) => (b"home:".as_slice(), relative),
        Err(_) => (b"path:".as_slice(), path),
    };
    let mut digest = Sha256::new();
    digest.update(domain);
    digest.update(identity.as_os_str().as_encoded_bytes());
    hex_encode(&digest.finalize())
}

fn private_text(s: &str) -> bool {
    s.contains("file://")
        || s.split(|c: char| {
            c.is_whitespace()
                || matches!(
                    c,
                    '=' | '(' | ')' | '[' | ']' | '"' | '\'' | '{' | '}' | ','
                )
        })
        .any(|word| {
            word.starts_with('/')
                || word.starts_with('\\')
                || word.starts_with("~/")
                || word.as_bytes().get(1) == Some(&b':')
                    && matches!(word.as_bytes().get(2), Some(b'/' | b'\\'))
        })
}

fn private_value(value: &Value) -> bool {
    match value {
        Value::String(s) => private_text(s),
        Value::Array(a) => a.iter().any(private_value),
        Value::Object(o) => o.iter().any(|(k, v)| {
            private_text(k)
                || scrub_text_secrets(k).1 != 0
                || matches!(
                    k.to_ascii_lowercase().replace(['_', '-'], "").as_str(),
                    "config"
                        | "configuration"
                        | "credentials"
                        | "credential"
                        | "auth"
                        | "token"
                        | "cwd"
                        | "projectpath"
                        | "vaporblob"
                )
                || private_value(v)
        }),
        _ => false,
    }
}

pub fn validate_value(value: &Value) -> Result<(), String> {
    if value.to_string().len() > 64 * 1024
        || private_value(value)
        || scrub_secrets(&mut value.clone()) != 0
    {
        return Err("Invalid facet value".into());
    }
    Ok(())
}

pub fn validate_key(kind: &str, id: &str, ns: &str) -> Result<(), String> {
    let valid_id = !id.is_empty()
        && id.len() <= 192
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:@+".contains(&c));
    let valid_ns = !ns.is_empty()
        && ns.len() <= 96
        && !ns.starts_with('/')
        && !ns.ends_with('/')
        && ns.split('/').all(|s| {
            !s.is_empty()
                && !matches!(s, "." | "..")
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.:@".contains(&c))
        });
    if !matches!(kind, "account" | "project" | "forum_post")
        || !valid_id
        || !valid_ns
        || scrub_text_secrets(id).1 != 0
        || scrub_text_secrets(ns).1 != 0
        || kind == "project"
            && !(id.len() == 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    {
        return Err("Invalid facet key".into());
    }
    Ok(())
}

pub(super) fn read_many<'a>(
    conn: &SqliteConn,
    kind: &str,
    ids: impl Iterator<Item = &'a String>,
) -> Result<EntityBags, String> {
    let ids: Vec<_> = ids.collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows=conn.query("SELECT entity_id,namespace,value_json FROM core_record_facets
        WHERE kind=?1 AND entity_id IN (SELECT value FROM json_each(?2)) AND value_json IS NOT NULL",
        &[SqlVal::from(kind), SqlVal::from(json!(ids).to_string())])?;
    let mut bags = EntityBags::new();
    for row in rows {
        let value = serde_json::from_str(&row.get_string(2))
            .map_err(|e| format!("invalid stored facet: {e}"))?;
        bags.entry(row.get_string(0))
            .or_default()
            .insert(row.get_string(1), value);
    }
    Ok(bags)
}

impl VaporStore {
    pub fn record_facets<'a>(
        &self,
        kind: &str,
        ids: impl Iterator<Item = &'a String>,
    ) -> Result<EntityBags, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        read_many(&guard.conn, kind, ids)
    }
    pub fn record_facet(
        &self,
        kind: &str,
        id: &str,
        namespace: &str,
    ) -> Result<Option<Value>, String> {
        validate_key(kind, id, namespace)?;
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.query("SELECT value_json FROM core_record_facets WHERE kind=?1 AND entity_id=?2 AND namespace=?3 AND value_json IS NOT NULL",
            &[kind.into(),id.into(),namespace.into()])?.first().map(|row|serde_json::from_str(&row.get_string(0)).map_err(|e|e.to_string())).transpose()
    }

    /// Atomically replaces one namespace value. JSON null removes that entry; the delete clock
    /// remains durable so a delayed earlier write cannot resurrect it after reconnect.
    pub fn patch_record_facet(
        &self,
        kind: &str,
        id: &str,
        ns: &str,
        value: &Value,
        now_ms: u64,
    ) -> Result<(), String> {
        validate_key(kind, id, ns)?;
        validate_value(value)?;
        let pk = serde_json::to_string(&[kind, id, ns]).map_err(|e| e.to_string())?;
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.with_tx(|conn| {
            let stamp=guard.stamp(now_ms)?;
            write(conn,kind,id,ns,value,stamp.as_str())?;
            conn.execute("DELETE FROM _vapor_outbox WHERE namespace='core' AND table_name='core_record_facets' AND pk=?1",&[pk.as_str().into()])?;
            let (op,envelope,columns)=if value.is_null(){("delete",json!({}),"[]")}else{("upsert",json!({"value":value}),"[\"value\"]")};
            conn.execute("INSERT INTO _vapor_outbox(namespace,table_name,pk,op,hlc,changed_cols_json,envelope_json)
                VALUES('core','core_record_facets',?1,?2,?3,?4,?5)",&[pk.as_str().into(),op.into(),stamp.as_str().into(),columns.into(),envelope.to_string().into()])?;
            Ok(())
        })
    }
}

fn write(
    conn: &SqliteConn,
    kind: &str,
    id: &str,
    ns: &str,
    value: &Value,
    stamp: &str,
) -> Result<usize, String> {
    conn.execute("INSERT INTO core_record_facets(kind,entity_id,namespace,value_json,hlc) VALUES(?1,?2,?3,?4,?5)
        ON CONFLICT(kind,entity_id,namespace) DO UPDATE SET value_json=excluded.value_json,hlc=excluded.hlc
        WHERE excluded.hlc > core_record_facets.hlc",
        &[kind.into(),id.into(),ns.into(),(!value.is_null()).then(||value.to_string()).into(),stamp.into()])
}

pub(super) fn apply(
    conn: &SqliteConn,
    change: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let Ok([kind, id, ns]) = serde_json::from_str::<[String; 3]>(&change.pk) else {
        return Ok(());
    };
    if validate_key(&kind, &id, &ns).is_err()
        || serde_json::to_string(&[&kind, &id, &ns]).map_err(|e| e.to_string())? != change.pk
    {
        return Ok(());
    }
    let (value, stamp) = match change.op.as_str() {
        "delete" => (&Value::Null, &change.hlc),
        "upsert" => {
            let Some(v) = change.envelope.get("value") else {
                return Ok(());
            };
            if validate_value(v).is_err() {
                return Ok(());
            }
            (v, change.col_hlcs.get("value").unwrap_or(&change.hlc))
        }
        _ => return Ok(()),
    };
    if stamp.parse_parts().is_none() {
        return Ok(());
    }
    let count = write(conn, &kind, &id, &ns, value, stamp.as_str())?;
    report.applied_rows += count;
    report.skipped_stale_fields += usize::from(count == 0);
    Ok(())
}

/// An older client may already have advanced its cursor after caching this table as opaque.
/// Replay those exact rows in bounded server-sequence order. All local copies remain recoverable.
pub(super) fn restore_older_client_records(conn: &SqliteConn) -> Result<(), String> {
    loop {
        let count=conn.with_tx(|conn| {
            let rows = conn.query("SELECT pk,server_seq,hlc,op,envelope_json,col_hlcs FROM _vapor_sync_envelopes
                WHERE namespace='core' AND table_name='core_record_facets'
                AND server_seq > COALESCE((SELECT CAST(value AS INTEGER) FROM _vapor_meta WHERE key='legacy_record_facets_seq'),0)
                ORDER BY server_seq LIMIT 64", &[])?;
            for row in &rows {
                let change = SyncChange {
                    namespace: "core".into(), table: "core_record_facets".into(), pk: row.get_string(0),
                    server_seq: row.get_i64(1), hlc: HlcStamp(row.get_string(2)), op: row.get_string(3),
                    envelope: serde_json::from_str(&row.get_string(4)).map_err(|e|e.to_string())?,
                    col_hlcs: serde_json::from_str(&row.get_string(5)).map_err(|e|e.to_string())?,
                    fence:0,changed_cols: vec![], device_id:None
                };
                apply(conn,&change,&mut ApplySyncReport::default())?;
            }
            if let Some(last)=rows.last() {
                conn.execute("INSERT OR REPLACE INTO _vapor_meta(key,value) VALUES('legacy_record_facets_seq',?1)",
                &[last.get_i64(1).to_string().into()])?;
            }
            Ok(rows.len())
        })?;
        if count < 64 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(op: SyncOp, seq: i64) -> SyncChange {
        SyncChange {
            server_seq: seq,
            namespace: op.namespace,
            table: op.table,
            pk: op.pk,
            op: op.op,
            hlc: op.hlc,
            fence: op.fence,
            changed_cols: op.changed_cols.into_keys().collect(),
            col_hlcs: BTreeMap::new(),
            envelope: op.envelope,
            device_id: None,
        }
    }

    #[test]
    fn facets_converge_after_pull_retry_tombstone_and_reopen() {
        let first = VaporStore::open_in_memory("a").unwrap();
        let path = std::env::temp_dir().join(format!(
            "vapor-facet-reopen-{}-{}.db",
            std::process::id(),
            now_ms_system()
        ));
        let second = VaporStore::open(&path, "b").unwrap();
        let home = Path::new("/private/users/one");
        let project = project_id(&home.join("src/vapor"), home);
        assert_eq!(
            project,
            project_id(Path::new("/home/two/src/vapor"), Path::new("/home/two"))
        );
        assert_ne!(project, project_id(&home.join("else/vapor"), home));
        for (kind, id, ns, v) in [
            (
                "project",
                project.as_str(),
                "example/label",
                json!({"label":"blue"}),
            ),
            ("account", "example:main", "a", json!([1, 2])),
            ("forum_post", "post-01", "b", json!(true)),
        ] {
            first.patch_record_facet(kind, id, ns, &v, 1000).unwrap();
        }
        let ops = first.pending_outbox_ops(10).unwrap();
        assert_eq!(ops.len(), 3);
        assert!(!serde_json::to_string(&ops).unwrap().contains("/private/"));
        let mut changes: Vec<_> = ops
            .into_iter()
            .enumerate()
            .map(|(i, op)| remote(op, i as i64 + 1))
            .collect();
        second.apply_remote_changes(&changes, 1100).unwrap();
        second.apply_remote_changes(&changes, 1101).unwrap();
        assert_eq!(second.outbox_len().unwrap(), 0);
        second
            .patch_record_facet("project", &project, "sibling", &json!(17), 1200)
            .unwrap();
        first
            .patch_record_facet("project", &project, "example/label", &Value::Null, 1400)
            .unwrap();
        let deleted = first
            .pending_outbox_ops(10)
            .unwrap()
            .into_iter()
            .find(|x| x.op == "delete")
            .unwrap();
        second
            .apply_remote_changes(&[remote(deleted, 4)], 1444)
            .unwrap();
        changes[0].server_seq = 5;
        second.apply_remote_changes(&changes[..1], 1445).unwrap();
        drop(second);
        let reopened = VaporStore::open(&path, "b").unwrap();
        assert_eq!(
            reopened
                .record_facet("project", &project, "example/label")
                .unwrap(),
            None
        );
        assert_eq!(
            reopened
                .record_facet("project", &project, "sibling")
                .unwrap(),
            Some(json!(17))
        );
        assert_eq!(
            reopened
                .record_facet("account", "example:main", "a")
                .unwrap(),
            Some(json!([1, 2]))
        );
        assert_eq!(
            reopened.record_facet("forum_post", "post-01", "b").unwrap(),
            Some(json!(true))
        );
        reopened
            .bind_sync_account("https://relay.test", "one")
            .unwrap();
        assert!(
            reopened
                .bind_sync_account("https://relay.test", "two")
                .is_err()
        );
        drop(reopened);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn upgrade_replays_opaque_facets_without_restarting_the_account_cursor() {
        let db = VaporStore::open_in_memory("upgrade").unwrap();
        let incoming = HlcStamp::format(20, 0, "1111111111111111");
        let guard = db.inner.lock().unwrap();
        let key = json!(["forum_post", "post-1", "labels"]).to_string();
        guard
            .conn
            .execute(
                "INSERT INTO _vapor_sync_envelopes
            (namespace,table_name,pk,server_seq,hlc,fence,op,col_hlcs,envelope_json)
            VALUES('core','core_record_facets',?1,42,?2,0,'upsert','{}',?3)",
                &[
                    key.into(),
                    incoming.as_str().into(),
                    json!({"value":"kept"}).to_string().into(),
                ],
            )
            .unwrap();
        guard
            .conn
            .execute(
                "INSERT OR REPLACE INTO _vapor_meta(key,value) VALUES('sync_watermark_seq','57')",
                &[],
            )
            .unwrap();
        restore_older_client_records(&guard.conn).unwrap();
        restore_older_client_records(&guard.conn).unwrap();
        drop(guard);
        assert_eq!(
            db.record_facet("forum_post", "post-1", "labels").unwrap(),
            Some(json!("kept"))
        );
        assert_eq!(db.sync_watermark_seq().unwrap(), 57);
        assert_eq!(db.outbox_len().unwrap(), 0);
    }

    #[test]
    fn wire_contains_only_scoped_values_and_refuses_private_inputs() {
        let db = VaporStore::open_in_memory("privacy").unwrap();
        for value in [
            json!({"config_dir":"/profiles/owner"}),
            json!({"config":{"hidden":1}}),
            json!({"nested":["open /mnt/private/checkout"]}),
            json!("C:\\private\\repo"),
            json!({"authorization":"private"}),
            json!({"_vapor_blob":{}}),
        ] {
            assert!(
                db.patch_record_facet("account", "one", "label", &value, 10)
                    .is_err()
            );
        }
        assert!(
            db.patch_record_facet("project", "/outside/home", "label", &json!(true), 10)
                .is_err()
        );
        assert!(
            db.patch_record_facet("account", "one", "../../escape", &json!(1), 10)
                .is_err()
        );
        assert!(db.pending_outbox_ops(1).unwrap().is_empty());
    }
}
