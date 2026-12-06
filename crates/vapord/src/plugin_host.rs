//! Desktop projection process. The daemon ships this executable beside vapord so the
//! TypeScript compiler and JS interpreter stay outside the latency-sensitive daemon.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use vapor_proto::ViewNode;
use vapor_store::{RegisteredPluginRecord, VaporStore};

static LOCAL_SOURCES: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

pub(crate) fn local_directory() -> Option<&'static std::path::PathBuf> {
    LOCAL_SOURCES.get()
}

pub fn set_local_directory(path: std::path::PathBuf) {
    let _ = LOCAL_SOURCES.set(path);
}

#[derive(Serialize, Deserialize)]
pub struct RenderRequest {
    pub action: RenderAction,
    pub plugins: Vec<RegisteredPluginRecord>,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RenderAction {
    WorkspacePages,
    WorkspacePage {
        id: String,
        owner: Option<String>,
        forum: Option<Box<vapor_proto::ForumSnapshot>>,
    },
    Icon {
        seed: String,
    },
    Name {
        context: Value,
    },
    Page {
        page: String,
        state: Value,
    },
    SessionSlots {
        slots: Vec<String>,
        rows: Vec<(String, Value)>,
    },
    Slots {
        slot: String,
        rows: Vec<(Value, ViewNode)>,
    },
}
pub fn session_slots(
    db: &VaporStore,
    slots: Vec<String>,
    rows: Vec<(String, Value)>,
) -> Result<Value, String> {
    invoke(db, RenderAction::SessionSlots { slots, rows })
}

pub fn workspace_pages(db: &VaporStore) -> Result<Vec<vapor_proto::WorkspacePage>, String> {
    serde_json::from_value(invoke(db, RenderAction::WorkspacePages)?).map_err(|e| e.to_string())
}

#[derive(Serialize, Deserialize)]
pub enum WorkspacePageLookup {
    Missing,
    OwnerChanged,
    Found(ViewNode),
}

// The host evaluates plugins into typed nodes before writing JSON. HTTP callers
// need the lookup envelope but can forward its already validated node directly.
#[derive(Deserialize)]
pub(crate) enum ProjectedPage {
    Missing,
    OwnerChanged,
    Found(Value),
}

pub fn workspace_page(
    db: &VaporStore,
    id: String,
    owner: Option<String>,
    project: &str,
) -> Result<WorkspacePageLookup, String> {
    workspace_page_result(db, id, owner, project)
}

pub(crate) fn workspace_page_result<T: serde::de::DeserializeOwned>(
    db: &VaporStore,
    id: String,
    owner: Option<String>,
    project: &str,
) -> Result<T, String> {
    let forum = if id == "forum" && owner.is_some() {
        Some(Box::new(db.forum_snapshot(project)?))
    } else {
        None
    };
    serde_json::from_value(invoke(
        db,
        RenderAction::WorkspacePage { id, owner, forum },
    )?)
    .map_err(|e| e.to_string())
}

pub fn plugin_page(db: &VaporStore, page: &str, state: Value) -> Result<ViewNode, String> {
    serde_json::from_value(plugin_page_json(db, page, state)?).map_err(|e| e.to_string())
}

pub(crate) fn plugin_page_json(db: &VaporStore, page: &str, state: Value) -> Result<Value, String> {
    invoke(
        db,
        RenderAction::Page {
            page: page.into(),
            state,
        },
    )
}
pub fn plugin_slots(
    db: &VaporStore,
    slot: &str,
    rows: Vec<(Value, ViewNode)>,
) -> Result<Vec<ViewNode>, String> {
    plugin_slot_values(db, slot, rows)?
        .into_iter()
        .map(|node| serde_json::from_value(node).map_err(|e| e.to_string()))
        .collect()
}

pub(crate) fn plugin_slot_values(
    db: &VaporStore,
    slot: &str,
    rows: Vec<(Value, ViewNode)>,
) -> Result<Vec<Value>, String> {
    let count = rows.len();
    if count > 128 {
        return Err("maximum 128 rows per projection".into());
    }
    let value = invoke(
        db,
        RenderAction::Slots {
            slot: slot.into(),
            rows,
        },
    )?;
    match value {
        Value::Array(nodes) if nodes.len() == count => Ok(nodes),
        _ => Err("plugin host returned an invalid slot batch".into()),
    }
}
pub fn plugin_name(
    db: &VaporStore,
    context: Value,
) -> Result<Option<vapor_proto::NameTaskOutput>, String> {
    let value = invoke(db, RenderAction::Name { context })?;
    serde_json::from_value(value).map_err(|e| e.to_string())
}

pub(crate) struct GeneratedArt {
    pub data: Vec<u8>,
    pub facet: Value,
}
impl GeneratedArt {
    pub fn store(mut self, db: &VaporStore, previous: Option<&Value>) -> Result<Value, String> {
        use sha2::{Digest, Sha256};
        let previous_sha = previous.and_then(|facet| facet.get("icon_sha256")?.as_str());
        let same = previous_sha.filter(|sha| *sha == format!("{:x}", Sha256::digest(&self.data)));
        let sha = match same {
            Some(sha) if db.get_blob(sha)?.is_some() => sha.to_owned(),
            _ => db.put_blob("image/png", &self.data, crate::DaemonState::now_secs())?,
        };
        self.facet["icon_sha256"] = Value::String(sha);
        Ok(self.facet)
    }
}
pub fn procedural_icon(db: &VaporStore, seed: String) -> Result<Value, String> {
    generate_procedural_art(db, seed)?.store(db, None)
}
pub(crate) fn generate_procedural_art(
    db: &VaporStore,
    seed: String,
) -> Result<GeneratedArt, String> {
    use base64::Engine;
    let mut icon = invoke(db, RenderAction::Icon { seed })?;
    let encoded = icon
        .as_object_mut()
        .and_then(|obj| obj.remove("png"))
        .ok_or("missing procedural PNG")?;
    let data = base64::engine::general_purpose::STANDARD
        .decode(encoded.as_str().ok_or("malformed PNG")?)
        .map_err(|e| e.to_string())?;
    Ok(GeneratedArt { data, facet: icon })
}

fn invoke(db: &VaporStore, action: RenderAction) -> Result<Value, String> {
    let background = matches!(
        &action,
        RenderAction::Name { .. } | RenderAction::Icon { .. }
    );
    let scopes: Vec<&str> = match &action {
        RenderAction::Icon { .. } => vec![],
        RenderAction::Name { .. } => vec!["name_task"],
        RenderAction::WorkspacePages
        | RenderAction::WorkspacePage { .. }
        | RenderAction::Page { .. } => vec!["workspace.pages"],
        RenderAction::Slots { slot, .. } => vec![slot.as_str()],
        RenderAction::SessionSlots { slots, .. } => slots.iter().map(String::as_str).collect(),
    };
    let plugins = db
        .list_registered_plugins()?
        .into_iter()
        .filter(|p| {
            p.enabled
                && p.approved_permissions
                    .ui_slots
                    .iter()
                    .any(|s| !scopes.is_empty() && (s == "*" || scopes.contains(&s.as_str())))
        })
        .collect();
    let input =
        serde_json::to_string(&RenderRequest { action, plugins }).map_err(|e| e.to_string())?;
    if input.len() > 4 * 1024 * 1024 {
        return Err("projection input exceeds 4 MiB".into());
    }
    let stdout = tokio::runtime::Handle::try_current()
        .map_err(|e| e.to_string())?
        .block_on(async {
            static UI_HOSTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
            static BACKGROUND_HOSTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
            let _permit = if background {
                tokio::time::timeout(Duration::from_secs(5), BACKGROUND_HOSTS.acquire())
                    .await
                    .map_err(|_| "background plugin queue busy")?
                    .map_err(|_| "background plugin queue closed")?
            } else {
                UI_HOSTS.try_acquire().map_err(|_| "plugin hosts busy")?
            };
            run_helper(None, &input, Duration::from_secs(3), LOCAL_SOURCES.get()).await
        })?;
    serde_json::from_str(&stdout).map_err(|e| e.to_string())
}

pub(crate) fn helper_command() -> Result<tokio::process::Command, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut dir = exe.parent().ok_or("unknown installation directory")?;
    if cfg!(debug_assertions) && dir.ends_with("deps") {
        dir = dir.parent().ok_or("missing debug directory")?;
    }
    let path = dir.join("vapor-plugin-host");
    let mut cmd = tokio::process::Command::new(path);
    cmd.env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok(cmd)
}

pub(crate) async fn run_helper(
    mode: Option<&str>,
    input: &str,
    timeout: Duration,
    local_sources: Option<&std::path::PathBuf>,
) -> Result<String, String> {
    let mut cmd = helper_command()?;
    if let Some(dir) = local_sources {
        cmd.env("VAPOR_LOCAL_PLUGIN_DIR", dir);
    }
    if let Some(mode) = mode {
        cmd.arg(mode);
    }
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let output = crate::plugins::collect_bounded_output(
        &mut child,
        input,
        tokio::time::Instant::now() + timeout,
        "vapor-plugin-host",
        if mode == Some("--sync-exchange") {
            9 * 1024 * 1024
        } else {
            1024 * 1024
        },
    )
    .await?;
    if !output.status.success() {
        return Err("workspace helper exited unsuccessfully".into());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod art_tests {
    use super::*;

    #[test]
    fn refreshing_art_metadata_reuses_the_tasks_existing_blob_reference() {
        let db = VaporStore::open_in_memory("art").unwrap();
        let art = |label| GeneratedArt {
            data: b"identical content".to_vec(),
            facet: serde_json::json!({"fallback_glyph":label}),
        };
        let first = art("A").store(&db, None).unwrap();
        let second = art("B").store(&db, Some(&first)).unwrap();
        assert_eq!(second["fallback_glyph"], "B");
        assert_eq!(second["icon_sha256"], first["icon_sha256"]);
        let blob = db
            .get_blob(first["icon_sha256"].as_str().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(blob.ref_count, 1);
    }
}
