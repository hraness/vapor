//! Generated native bindings share the same store and wire models as the Rust TUI.
use crate::AppCoreStore;
use std::sync::Arc;
use vapor_proto::ViewportClass;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum SurfaceError {
    #[error("{message}")]
    Invalid { message: String },
    #[error("{message}")]
    Unavailable { message: String },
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
        self.store
            .apply_event_json(&json)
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

/// Fold the paired host's projects using the same repository/worktree grouping as Rust clients.
#[uniffi::export]
pub fn fold_projects_json(projects_json: String) -> Result<String, SurfaceError> {
    let projects: Vec<vapor_proto::ProjectInfo> =
        serde_json::from_str(&projects_json).map_err(|e| invalid(e.to_string()))?;
    serde_json::to_string(&crate::fold_project_worktrees(&projects))
        .map_err(|e| invalid(e.to_string()))
}

/// Reduce an event without opening a database or running package code on the UI thread.
#[uniffi::export]
pub fn reduce_pool_event_json(
    snapshot_json: String,
    event_json: String,
    host_id: Option<String>,
) -> Result<String, SurfaceError> {
    let mut snapshot: vapor_proto::PoolSnapshot =
        serde_json::from_str(&snapshot_json).map_err(|e| invalid(e.to_string()))?;
    let (event, host) =
        crate::pool_projection::decode(&event_json, host_id.map(vapor_proto::HostId))
            .map_err(invalid)?;
    crate::pool_projection::apply(&mut snapshot, event, host.as_ref()).map_err(invalid)?;
    serde_json::to_string(&snapshot).map_err(|e| invalid(e.to_string()))
}

#[cfg(test)]
mod native_projection_tests {
    use super::*;
    use serde_json::{Value, json};

    fn reduce(snapshot: &Value, event: Value, host: Option<&str>) -> Value {
        let output = reduce_pool_event_json(
            snapshot.to_string(),
            event.to_string(),
            host.map(str::to_owned),
        )
        .unwrap();
        serde_json::from_str(&output).unwrap()
    }

    #[test]
    fn paired_events_preserve_host_identity_and_old_snapshots() {
        let account = |host: &str| json!({"id":"same","label":host,"provider":"codex","host_id":host,"readiness":"ready","active_sessions":0,"active_frontier_sessions":0,"supports_images":true});
        let lease = |host: &str| json!({"token":1,"host_id":host,"session_id":"session","account_id":"same","provider":"codex","tier":"standard","acquired_at_secs":1,"expires_at_secs":2});
        let mut state = json!({"generated_at_secs":42,"metadata":{"scope":"paired"},"accounts":[account("a"),account("b")],"leases":[lease("a"),lease("b")]});
        let mut update = account("b");
        update["type"] = json!("account_updated");
        update["label"] = json!("Updated");
        state = reduce(&state, update, Some("b"));
        assert_eq!(state["accounts"][0]["label"], "a");
        assert_eq!(state["accounts"][1]["label"], "Updated");
        let usage = json!({"observed_at_secs":1,"groups":[],"earned_reset_available":false,"five_hour":{"used":25,"resets_at_secs":77,"window_secs":18000}});
        state = reduce(
            &state,
            json!({"type":"usage_observed","account_id":"same","provider":"codex","usage":usage}),
            Some("b"),
        );
        state = reduce(
            &state,
            json!({"type":"limit_hit","session_id":"session","account_id":"same","provider":"codex","reason":"usage"}),
            Some("b"),
        );
        assert_eq!(state["accounts"][0]["readiness"], "ready");
        assert_eq!(
            state["accounts"][1]["readiness"]["limited"]["resets_at_secs"],
            77
        );
        state = reduce(
            &state,
            json!({"type":"lease_released","token":1,"session_id":"session"}),
            Some("a"),
        );
        assert_eq!(state["leases"].as_array().unwrap().len(), 1);
        assert_eq!(state["leases"][0]["host_id"], "b");
        assert_eq!(state["generated_at_secs"], 42);
        assert_eq!(state["metadata"], json!({"scope":"paired"}));
        let mut legacy = account("a");
        legacy.as_object_mut().unwrap().remove("host_id");
        let snapshot = reduce(
            &state,
            json!({"type":"snapshot","generated_at_secs":1,"accounts":[legacy],"leases":[],"metadata":{}}),
            None,
        );
        assert!(snapshot["accounts"][0].get("host_id").is_none());
    }

    #[test]
    fn stateful_relay_events_update_only_the_originating_host() {
        let core = SurfaceCore::open("mobile".into(), None).unwrap();
        let event = |value: Value| core.apply_event(value.to_string()).unwrap();
        let account = |host: &str| json!({"host_id":host,"id":"shared","label":host,"provider":"codex","readiness":"ready","active_sessions":0,"active_frontier_sessions":0,"supports_images":true});
        let lease = |host: &str| json!({"host_id":host,"token":17,"session_id":"s","account_id":"shared","provider":"codex","tier":"standard","acquired_at_secs":1,"expires_at_secs":2});
        let aggregate = json!({"type":"snapshot","accounts":[account("a"),account("b")],"leases":[lease("a"),lease("b")],"generated_at_secs":2,"metadata":{}});
        event(aggregate.clone());
        event(
            json!({"type":"limit_hit","host_id":"b","session_id":"s","account_id":"shared","provider":"codex","reason":"limited"}),
        );
        event(
            json!({"type":"usage_observed","host_id":"b","account_id":"shared","provider":"codex","usage":{"observed_at_secs":1,"groups":[],"earned_reset_available":false}}),
        );
        event(json!({"type":"lease_released","host_id":"b","token":17,"session_id":"s"}));
        let state = core.store.snapshot();
        assert_eq!(
            state.accounts[0].readiness,
            vapor_proto::AccountReadiness::Ready
        );
        assert!(state.accounts[0].usage.is_none());
        assert!(matches!(
            state.accounts[1].readiness,
            vapor_proto::AccountReadiness::Limited { .. }
        ));
        assert!(state.accounts[1].usage.is_some());
        assert_eq!(state.leases.len(), 1);
        assert_eq!(state.leases[0].host_id.0, "a");

        for host in ["a", "b", "b"] {
            event(
                json!({"type":"task_updated","host_id":host,"id":"shared","prompt":"hello","title":host,"provider":"codex","cwd":"/tmp","project":"demo","rex_session":"s","state":"working","headline":"Working","created_at_secs":1,"updated_at_secs":1}),
            );
        }
        let sessions = || {
            serde_json::from_str::<crate::SessionPresentation>(&core.sessions(360.).unwrap())
                .unwrap()
        };
        assert_eq!(sessions().total_matching, 2);
        event(json!({"type":"task_removed","host_id":"b","task_id":"shared"}));
        let presentation = sessions();
        assert_eq!(presentation.total_matching, 1);
        assert_eq!(
            presentation
                .sections
                .iter()
                .flat_map(|section| &section.rows)
                .next()
                .unwrap()
                .task
                .title,
            "a"
        );

        for (kind, mut row) in [
            ("account_updated", account("a")),
            ("lease_acquired", lease("a")),
        ] {
            row["type"] = json!(kind);
            assert!(
                reduce_pool_event_json(aggregate.to_string(), row.to_string(), Some("b".into()))
                    .is_err()
            );
        }
        let mut foreign = aggregate.clone();
        foreign["host_id"] = json!("b");
        assert!(core.apply_event(foreign.to_string()).is_err());
        assert_eq!(core.store.snapshot(), state);
        event(
            json!({"type":"snapshot","host_id":"b","accounts":[],"leases":[],"metadata":{},"generated_at_secs":7}),
        );
        let remaining = core.store.snapshot();
        assert_eq!(remaining.accounts.len(), 1);
        assert_eq!(remaining.accounts[0].label, "a");
        assert_eq!(remaining.leases, state.leases);
    }

    #[test]
    fn project_groups_keep_distinct_hosts_and_orphan_worktrees() {
        let project = |host, name, parent| json!({"name":name,"path":format!("/{host}/{name}"),"active_rex_session":false,"host_id":host,"worktree_of":parent});
        let projects = json!([
            project("a", "repo", None),
            project("b", "repo", None),
            project("b", "fix", Some("repo")),
            project("b", "notes", Some("other"))
        ]);
        let output = fold_projects_json(projects.to_string()).unwrap();
        let groups: Vec<crate::FoldedProjectGroup> = serde_json::from_str(&output).unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].repo_name, "other");
        assert_eq!(groups[0].worktrees[0].name, "notes");
        assert_eq!(groups[1].primary.path, "/a/repo");
        assert!(groups[1].worktrees.is_empty());
        assert_eq!(groups[2].primary.path, "/b/repo");
        assert_eq!(groups[2].worktrees[0].name, "fix");
    }
}

/// Batched project palette ranking, preserving native grapheme boundaries.
#[uniffi::export]
pub fn project_fuzzy_scores_json(
    query: String,
    candidates_json: String,
) -> Result<String, SurfaceError> {
    use unicode_normalization::UnicodeNormalization;
    use unicode_segmentation::UnicodeSegmentation;
    let needle: String = query.to_lowercase().nfc().collect();
    let candidates: Vec<String> =
        serde_json::from_str(&candidates_json).map_err(|e| invalid(e.to_string()))?;
    let scores: Vec<Option<usize>> = candidates
        .iter()
        .map(|candidate| {
            let text: String = candidate.to_lowercase().nfc().collect();
            if needle.is_empty() {
                return Some(0);
            }
            if text == needle {
                return Some(1000);
            }
            if text.starts_with(&needle) {
                return Some(850);
            }
            if let Some(offset) = text.find(&needle) {
                return Some(700 - text[..offset].graphemes(true).count().min(100));
            }
            let mut chars = text.graphemes(true);
            needle
                .graphemes(true)
                .all(|item| chars.by_ref().any(|s| s == item))
                .then_some(100)
        })
        .collect();
    serde_json::to_string(&scores).map_err(|e| invalid(e.to_string()))
}
