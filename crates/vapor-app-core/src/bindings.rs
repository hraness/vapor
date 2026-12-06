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
        Ok(Arc::new(Self { store }))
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
