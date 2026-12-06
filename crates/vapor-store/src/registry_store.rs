use super::*;
use serde_json::json;

struct Review<'a> {
    package: &'a SignedPackage,
    raw: &'a [u8],
    publisher: &'a str,
    host: &'a str,
    digest: String,
}
enum Decision<'a> {
    Preview,
    Local { allow_new: bool },
    Reviewed { token: &'a str },
}
impl VaporStore {
    pub fn stage_signed_package(&self, raw: &[u8], publisher: &str) -> Result<Value, String> {
        let pkg = read_package(raw, publisher)?;
        let digest = hex_encode(&Sha256::digest(raw));
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.execute("INSERT OR IGNORE INTO _vapor_staged_packages(id,sha256,publisher,bundle) VALUES(?1,?2,?3,?4)",
            &[SqlVal::from(pkg.id.as_str()),SqlVal::from(digest.as_str()),SqlVal::from(publisher),SqlVal::from(raw.to_vec())])?;
        Ok(
            json!({"id":pkg.id,"version":pkg.version,"sha256":digest,"bytes":raw.len(),"publisher":publisher}),
        )
    }

    pub fn local_registry_index(&self) -> Result<Vec<Value>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows=guard.conn.query("SELECT id,sha256,publisher,length(bundle),json_extract(CAST(bundle AS TEXT),'$.version')
             FROM _vapor_staged_packages UNION SELECT o.id,o.sha256,o.publisher,length(o.bundle),json_extract(CAST(o.bundle AS TEXT),'$.version')
             FROM _vapor_plugin_offers o LEFT JOIN _vapor_plugins p ON p.plugin_id=o.id
             WHERE o.bundle IS NOT NULL AND (p.plugin_id IS NULL OR (p.signer_pubkey_hex=o.publisher AND p.signature_hex!=o.signature))
             ORDER BY 1,2", &[])?;
        Ok(rows.iter().map(|r|json!({"id":r.get_string(0),"sha256":r.get_string(1),"publisher":r.get_string(2),"bytes":r.get_u64(3),"version":r.get_string(4)})).collect())
    }

    /// Advertise only artifacts admitted to account sync; private, merely staged source stays local.
    pub fn shareable_registry_index(&self) -> Result<Vec<Value>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows=guard.conn.query("SELECT id,sha256,publisher,length(bundle),json_extract(CAST(bundle AS TEXT),'$.version')
            FROM _vapor_plugin_offers WHERE bundle IS NOT NULL ORDER BY id",&[])?;
        Ok(rows.iter().map(|r|json!({"id":r.get_string(0),"sha256":r.get_string(1),"publisher":r.get_string(2),"bytes":r.get_u64(3),"version":r.get_string(4)})).collect())
    }

    pub fn shareable_registry_blob(&self, sha: &str) -> Result<Option<(Vec<u8>, String)>, String> {
        let row = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.conn.query("SELECT bundle,publisher FROM _vapor_plugin_offers WHERE sha256=?1 AND bundle IS NOT NULL LIMIT 1",&[SqlVal::from(sha)])?
        };
        let Some(row) = row.first() else {
            return Ok(None);
        };
        let raw = row.get_blob(0);
        let publisher = row.get_string(1);
        let _package = read_package(&raw, &publisher)?;
        let mut contents: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
        if scrub_secrets(&mut contents) > 0 || hex_encode(&Sha256::digest(&raw)) != sha {
            return Ok(None);
        }
        Ok(Some((raw, publisher)))
    }

    pub fn staged_package(
        &self,
        id: &str,
        sha256: &str,
    ) -> Result<Option<(Vec<u8>, String)>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.conn.query("SELECT bundle,publisher FROM _vapor_staged_packages WHERE id=?1 AND sha256=?2 UNION ALL SELECT bundle,publisher
            FROM _vapor_plugin_offers WHERE id=?1 AND sha256=?2 AND bundle IS NOT NULL LIMIT 1",&[SqlVal::from(id),SqlVal::from(sha256)])?.first()
            .map(|r|(r.get_blob(0),r.get_string(1))))
    }

    pub fn registry_package(
        &self,
        raw: &[u8],
        publisher: &str,
        sha: &str,
        host: &str,
        token: Option<&str>,
        now: u64,
    ) -> Result<RegistryPreview, String> {
        let package = read_package(raw, publisher)?;
        let digest = hex_encode(&Sha256::digest(raw));
        if digest != sha {
            return Err("package digest mismatch".into());
        }
        let request = Review {
            package: &package,
            raw,
            publisher,
            host,
            digest,
        };
        let decision = token.map_or(Decision::Preview, |token| Decision::Reviewed { token });
        Ok(self.bundle_transaction(request, decision, now)?.0)
    }

    pub(super) fn install_verified_package(
        &self,
        package: &SignedPackage,
        publisher: &str,
        raw: &[u8],
        allow_new: bool,
        now: u64,
    ) -> Result<(RegisteredPluginRecord, PermissionDiff), String> {
        let request = Review {
            package,
            publisher,
            raw,
            host: "",
            digest: hex_encode(&Sha256::digest(raw)),
        };
        let (review, installed) =
            self.bundle_transaction(request, Decision::Local { allow_new }, now)?;
        Ok((
            installed.ok_or("missing installed package")?,
            review.added_permissions,
        ))
    }

    fn bundle_transaction(
        &self,
        request: Review<'_>,
        decision: Decision<'_>,
        now: u64,
    ) -> Result<(RegistryPreview, Option<RegisteredPluginRecord>), String> {
        let Review {
            package,
            publisher,
            raw,
            host,
            digest,
        } = request;
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.with_tx(|conn|{
            let rows=conn.query("SELECT signer_pubkey_hex,signature_hex,approved_permissions_json,enabled FROM _vapor_plugins WHERE plugin_id=?1",&[SqlVal::from(package.id.as_str())])?;
            let prior=rows.first();
            if prior.is_some_and(|r|!r.get_string(0).eq_ignore_ascii_case(publisher)){
                return Err("plugin signer does not match the installed publisher".into());
            }
            let grants=prior.map(|r|serde_json::from_str::<PluginPermissions>(&r.get_string(2))).transpose().map_err(|e|e.to_string())?;
            let diff=diff_plugin_permissions(grants.as_ref(),&package.permissions);
            let state=prior.map(|r|(r.get_string(1),r.get_string(2),r.get_i64(3)));
            let precondition=serde_json::to_vec(&(host,&package.id,&package.version,publisher,&digest,&diff,state)).map_err(|e|e.to_string())?;
            let preview=RegistryPreview{id:package.id.clone(),version:package.version.clone(),publisher:publisher.into(),sha256:digest,
                requested_permissions:package.permissions.clone(),added_permissions:diff,approval_token:hex_encode(&Sha256::digest(precondition))};
            match decision {
                Decision::Preview=>return Ok((preview,None)),
                Decision::Reviewed{token} if token!=preview.approval_token =>return Err("stale approval".into()),
                Decision::Local{allow_new:false} if preview.added_permissions.requires_approval()=>return Err("plugin requests new capability scopes requiring approval".into()),
                _=>{}
            }
            let perms=serde_json::to_string(&package.permissions).map_err(|e|e.to_string())?;
            conn.execute("INSERT INTO _vapor_plugins(plugin_id,version,signer_pubkey_hex,signature_hex,permissions_json,approved_permissions_json,source_ts,enabled,installed_at_secs)
                VALUES(?1,?2,?3,?4,?5,?5,?6,1,?7) ON CONFLICT(plugin_id) DO UPDATE SET version=excluded.version,signature_hex=excluded.signature_hex,
                permissions_json=excluded.permissions_json,approved_permissions_json=excluded.approved_permissions_json,source_ts=excluded.source_ts,installed_at_secs=excluded.installed_at_secs",
                &[SqlVal::from(package.id.as_str()),SqlVal::from(package.version.as_str()),SqlVal::from(publisher),SqlVal::from(package.signature.as_str()),SqlVal::from(perms),SqlVal::from(package.source.as_str()),SqlVal::from(now)])?;
            let clock=guard.stamp(now.saturating_mul(1000).max(now_ms_system()))?;
            offers::queue(conn,package,publisher,raw,clock.as_str())?;
            Ok((preview,Some(RegisteredPluginRecord{plugin_id:package.id.clone(),version:package.version.clone(),signer_pubkey_hex:publisher.into(),signature_hex:package.signature.clone(),
                permissions:package.permissions.clone(),approved_permissions:package.permissions.clone(),source_ts:Some(package.source.clone()),enabled:prior.is_none_or(|r|r.get_i64(3)!=0),installed_at_secs:now})))
        })
    }
}
fn read_package(raw: &[u8], publisher: &str) -> Result<SignedPackage, String> {
    if raw.len() > MAX_PACKAGE_BYTES {
        return Err("bundle too large".into());
    }
    let package: SignedPackage = serde_json::from_slice(raw).map_err(|e| e.to_string())?;
    package.verify(publisher)?;
    Ok(package)
}
