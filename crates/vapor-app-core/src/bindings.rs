//! Generated native bindings share the same store and wire models as the Rust TUI.
use crate::AppCoreStore;
use std::sync::Arc;
use vapor_proto::ViewportClass;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SurfaceError {
    #[error("{message}")]
    Invalid { message: String },
}

#[derive(uniffi::Object)]
pub struct SurfaceCore {
    store: AppCoreStore,
    device_id: String,
}

#[uniffi::export]
impl SurfaceCore {
    #[uniffi::constructor]
    pub fn open(device_id: String, path: Option<String>) -> Result<Arc<Self>, SurfaceError> {
        let store = match path {
            Some(path) => AppCoreStore::open(std::path::Path::new(&path), &device_id),
            None => AppCoreStore::new_in_memory(&device_id),
        }
        .map_err(|message| SurfaceError::Invalid { message })?;
        Ok(Arc::new(Self { store, device_id }))
    }
    pub fn stage_signed_package(
        &self,
        bytes: Vec<u8>,
        publisher: String,
    ) -> Result<String, SurfaceError> {
        let entry = self
            .store
            .store()
            .stage_signed_package(&bytes, &publisher)
            .map_err(invalid)?;
        Ok(entry.to_string())
    }
    pub fn pending_signed_packages(&self) -> Result<String, SurfaceError> {
        let packages = self.store.store().local_registry_index().map_err(invalid)?;
        Ok(serde_json::json!({"schema":1,"packages":packages}).to_string())
    }
    pub fn preview_signed_package(
        &self,
        id: String,
        sha256: String,
    ) -> Result<String, SurfaceError> {
        self.review_signed_package(&id, &sha256, None)
    }
    pub fn install_signed_package(
        &self,
        id: String,
        sha256: String,
        approval_token: String,
    ) -> Result<String, SurfaceError> {
        self.review_signed_package(&id, &sha256, Some(&approval_token))
    }
    pub fn update_tasks(&self, json: String) -> Result<(), SurfaceError> {
        let records = serde_json::from_str(&json).map_err(|e| SurfaceError::Invalid {
            message: e.to_string(),
        })?;
        self.store
            .replace_tasks(records)
            .map_err(|message| SurfaceError::Invalid { message })
    }
    pub fn apply_event(&self, json: String) -> Result<(), SurfaceError> {
        let event = serde_json::from_str(&json).map_err(|e| SurfaceError::Invalid {
            message: e.to_string(),
        })?;
        self.store
            .apply_event(event)
            .map_err(|message| SurfaceError::Invalid { message })
    }
    pub fn evaluate_slot(
        &self,
        slot: String,
        entity_json: String,
        default_json: String,
    ) -> Result<String, SurfaceError> {
        let error = |e: serde_json::Error| SurfaceError::Invalid {
            message: e.to_string(),
        };
        let entity = serde_json::from_str(&entity_json).map_err(error)?;
        let default = serde_json::from_str(&default_json).map_err(error)?;
        serde_json::to_string(&self.store.evaluate_slot(&slot, &entity, default)).map_err(error)
    }
    pub fn workspace_pages(&self) -> Result<String, SurfaceError> {
        serde_json::to_string(&self.store.workspace_pages()).map_err(|e| invalid(e.to_string()))
    }
    pub fn evaluate_page(&self, page: String, state_json: String) -> Result<String, SurfaceError> {
        let state = serde_json::from_str(&state_json).map_err(|e| SurfaceError::Invalid {
            message: e.to_string(),
        })?;
        let node = self
            .store
            .evaluate_page(&page, &state)
            .map_err(|message| SurfaceError::Invalid { message })?;
        serde_json::to_string(&node).map_err(|e| SurfaceError::Invalid {
            message: e.to_string(),
        })
    }
    pub fn search(&self, query: String) {
        self.store.set_search_query(query)
    }
    pub fn select(&self, id: Option<String>) {
        self.store.select_task(id)
    }
    pub fn sessions(&self, width: f32) -> Result<String, SurfaceError> {
        serde_json::to_string(
            &self
                .store
                .present_sessions(ViewportClass::from_width_pt(width)),
        )
        .map_err(|e| SurfaceError::Invalid {
            message: e.to_string(),
        })
    }
}

fn invalid(message: String) -> SurfaceError {
    SurfaceError::Invalid { message }
}
impl SurfaceCore {
    fn review_signed_package(
        &self,
        id: &str,
        digest: &str,
        token: Option<&str>,
    ) -> Result<String, SurfaceError> {
        let db = self.store.store();
        let (raw, publisher) = db
            .staged_package(id, digest)
            .map_err(invalid)?
            .ok_or_else(|| invalid("Package is unavailable on this device".into()))?;
        let package: vapor_store::SignedPackage =
            serde_json::from_slice(&raw).map_err(|e| invalid(e.to_string()))?;
        package.verify(&publisher).map_err(invalid)?;
        crate::TsPluginEngine::new()
            .register_ts_plugin(id, &package.source)
            .map_err(invalid)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let preview = db
            .registry_package(&raw, &publisher, digest, &self.device_id, token, now)
            .map_err(invalid)?;
        if token.is_some() {
            let installed = db
                .list_registered_plugins()
                .map_err(invalid)?
                .into_iter()
                .find(|p| p.plugin_id == id)
                .ok_or_else(|| invalid("Missing installed package".into()))?;
            self.store
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .ts_engine
                .register_installed_plugin(&installed)
                .map_err(invalid)?;
        }
        serde_json::to_string(&preview).map_err(|e| invalid(e.to_string()))
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;
    #[test]
    fn reviewed_package_survives_reopen_and_requires_approval_on_each_device() {
        let dir = std::env::temp_dir().join(format!(
            "vapor-local-consent-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("ios.db").to_string_lossy().into_owned();
        let left = SurfaceCore::open("first".into(), Some(path.clone())).unwrap();
        let right = SurfaceCore::open("other".into(), None).unwrap();
        let (key, publisher) = vapor_store::generate_ed25519_keypair().unwrap();
        let permissions = vapor_proto::PluginPermissions {
            ui_slots: vec!["workspace.pages".into()],
            ..Default::default()
        };
        let source = r#"export default definePlugin({id:"example/page",pages:{sample:{render(){return {kind:"default_slot"};}}}});"#;
        let signature = vapor_store::sign_plugin_bundle(
            &key,
            "example/page",
            "1.0.0",
            source.as_bytes(),
            &permissions,
        )
        .unwrap();
        let bytes = serde_json::to_vec_pretty(&vapor_store::SignedPackage {
            id: "example/page".into(),
            version: "1.0.0".into(),
            source: source.into(),
            permissions,
            signature,
        })
        .unwrap();
        let staged: serde_json::Value = serde_json::from_str(
            &left
                .stage_signed_package(bytes.clone(), publisher.clone())
                .unwrap(),
        )
        .unwrap();
        right.stage_signed_package(bytes, publisher).unwrap();
        let digest = staged["sha256"].as_str().unwrap().to_owned();
        let id = "example/page".to_owned();
        let preview: serde_json::Value = serde_json::from_str(
            &left
                .preview_signed_package(id.clone(), digest.clone())
                .unwrap(),
        )
        .unwrap();
        assert!(left.evaluate_page("sample".into(), "{}".into()).is_err());
        let token = preview["approval_token"].as_str().unwrap().to_owned();
        assert!(
            right
                .install_signed_package(id.clone(), digest.clone(), token.clone())
                .is_err()
        );
        left.install_signed_package(id, digest, token).unwrap();
        assert!(
            left.evaluate_page("sample".into(), "{}".into())
                .unwrap()
                .contains("default_slot")
        );
        drop(left);
        let reopened = SurfaceCore::open("first".into(), Some(path)).unwrap();
        assert!(
            reopened
                .evaluate_page("sample".into(), "{}".into())
                .unwrap()
                .contains("default_slot")
        );
        assert!(right.evaluate_page("sample".into(), "{}".into()).is_err());
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
