//! JSON fields above the inline threshold travel as authenticated, immutable blobs.
use crate::{VaporStore, hex_encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use vapor_proto::SyncOp;

pub const MAX_BLOB: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct JsonBlob {
    pub sha256: String,
    pub bytes: usize,
    pub mime: String,
}

impl JsonBlob {
    pub fn from_value(value: &Value) -> Result<Option<Self>, String> {
        let Some(object) = value.as_object() else {
            return Ok(None);
        };
        let Some(raw) = object.get("_vapor_blob") else {
            return Ok(None);
        };
        if object.len() != 1 {
            return Ok(None);
        }
        let reference: Self =
            serde_json::from_value(raw.clone()).map_err(|_| "invalid JSON blob")?;
        if reference.bytes > MAX_BLOB
            || reference.mime != "application/json"
            || reference.sha256.len() != 64
            || !reference
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("invalid JSON blob reference".into());
        }
        Ok(Some(reference))
    }
}

/// Returns false if a single column exceeds the blob limit. Keep that row queued.
pub fn externalize(db: &VaporStore, op: &mut SyncOp, now: u64) -> Result<bool, String> {
    let Some(columns) = op.envelope.as_object_mut() else {
        return Ok(true);
    };
    for (key, value) in columns {
        if key == "_col_hlcs" {
            continue;
        }
        let raw = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        if raw.len() <= 8192 {
            continue;
        }
        if raw.len() > MAX_BLOB {
            return Ok(false);
        }
        let sha = hex_encode(&Sha256::digest(&raw));
        if db.get_blob(&sha)?.is_none() {
            db.put_blob("application/json", &raw, now)?;
        }
        let reference = serde_json::json!({"_vapor_blob":JsonBlob{sha256:sha,bytes:raw.len(),mime:"application/json".into()}});
        *value = reference.clone();
        if let Some(changed) = op.changed_cols.get_mut(key) {
            *changed = reference;
        }
    }
    Ok(true)
}

pub fn column_refs(envelope: &Value) -> Result<Vec<JsonBlob>, String> {
    envelope
        .as_object()
        .into_iter()
        .flat_map(|obj| obj.values())
        .filter_map(|v| JsonBlob::from_value(v).transpose())
        .collect()
}
