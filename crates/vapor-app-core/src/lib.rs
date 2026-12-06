//! Shared client brain (`AppCoreStore`), Embedded TypeScript + pure-compute WASM sandbox,
//! first-party `.ts` plugins (`@vapor/bonsai-namer`, `@vapor/forum`), procedural `128×128` icons,
//! and C-ABI / Swift FFI surface for `vapor-tui`, `Vapor.app`, and `VaporIOS`.

uniffi::setup_scaffolding!();
pub mod bindings;
pub mod builtin_plugins;
pub mod ffi;
pub mod icons;
mod presentation_limits;
pub mod presenter;
pub mod ts_runtime;
pub mod ts_strip;
pub mod wasm_compute;

use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use vapor_proto::{
    ForumSnapshot, NameTaskOutput, PoolEvent, PoolSnapshot, ProjectInfo, TaskRecord, ThemeTokens,
    ViewNode, ViewportClass,
};
use vapor_store::VaporStore;

pub use builtin_plugins::{BONSAI_NAMER_TS, FORUM_PLUGIN_TS};
pub use icons::{
    ProceduralIcon, SESSION_FALLBACK_GLYPHS, generate_procedural_icon_png, parse_hex_rgba,
    render_canvas2d_pixmap,
};
pub use presenter::{
    FoldedProjectGroup, InputMode, KeyIntent, KeyStroke, PresentedSessionRow,
    PresentedSessionSection, SessionBrowser, SessionBucket, SessionPresentation, WorkspaceTab,
    fold_project_worktrees, resolve_key_intent,
};
pub use ts_runtime::{
    DEFAULT_MAX_MEMORY_BYTES, DEFAULT_SLOT_FUEL, DEFAULT_SLOT_TIMEOUT, TsPluginEngine,
    TsSandboxLimits, compose_slot_advice,
};
pub use ts_strip::strip_typescript;
pub use vapor_proto::{WorkspacePage, valid_workspace_page_id};
pub use wasm_compute::WasmComputeInstance;

struct CoreInner {
    snapshot: PoolSnapshot,
    projects: Vec<ProjectInfo>,
    live_tasks: Option<Vec<TaskRecord>>,
    browser: SessionBrowser,
    ts_engine: TsPluginEngine,
}

/// Thread-safe unified client state store shared across `vapor-tui`, `Vapor.app`, and `VaporIOS`.
#[derive(Clone)]
pub struct AppCoreStore {
    db: VaporStore,
    inner: Arc<Mutex<CoreInner>>,
}

impl std::fmt::Debug for AppCoreStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppCoreStore").finish_non_exhaustive()
    }
}

impl AppCoreStore {
    /// Creates an in-memory [`AppCoreStore`] preloaded with `@vapor/bonsai-namer` and `@vapor/forum`.
    pub fn new_in_memory(device_id: &str) -> Result<Self, String> {
        let db = VaporStore::open_in_memory(device_id)?;
        Self::from_store(db)
    }

    /// Opens an [`AppCoreStore`] backed by an on-disk SQLite `vapor.db`.
    pub fn open(db_path: &Path, device_id: &str) -> Result<Self, String> {
        let db = VaporStore::open(db_path, device_id)?;
        Self::from_store(db)
    }

    /// Wraps an existing [`VaporStore`] and initializes built-in `.ts` plugins (`@vapor/bonsai-namer`, `@vapor/forum`).
    pub fn from_store(db: VaporStore) -> Result<Self, String> {
        let mut ts_engine = TsPluginEngine::new();
        ts_engine.register_ts_plugin("@vapor/bonsai-namer", BONSAI_NAMER_TS)?;
        ts_engine.register_ts_plugin("@vapor/forum", FORUM_PLUGIN_TS)?;
        for plugin in db.list_registered_plugins()? {
            ts_engine.register_installed_plugin(&plugin)?;
        }

        Ok(Self {
            db,
            inner: Arc::new(Mutex::new(CoreInner {
                snapshot: PoolSnapshot::default(),
                projects: Vec::new(),
                live_tasks: None,
                browser: SessionBrowser::new(),
                ts_engine,
            })),
        })
    }

    /// Returns the underlying SQLite [`VaporStore`].
    #[must_use]
    pub fn store(&self) -> &VaporStore {
        &self.db
    }

    /// Returns the canonical Obsidian Swiss-Grid design tokens.
    #[must_use]
    pub fn theme_tokens(&self) -> ThemeTokens {
        ThemeTokens::obsidian_swiss_grid()
    }

    /// Replaces the live [`PoolSnapshot`].
    pub fn apply_snapshot(&self, snapshot: PoolSnapshot) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot = snapshot;
    }

    /// Returns the current [`PoolSnapshot`].
    pub fn snapshot(&self) -> PoolSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot
            .clone()
    }

    /// Replaces the known project list and folds git worktrees on presentation.
    pub fn set_projects(&self, projects: Vec<ProjectInfo>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.projects = projects;
    }

    /// Returns git-worktree-folded project groups.
    pub fn folded_projects(&self) -> Vec<FoldedProjectGroup> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        fold_project_worktrees(&guard.projects)
    }

    /// Applies an incremental [`PoolEvent`] to both `PoolSnapshot` and `core_tasks`.
    pub fn apply_event(&self, event: PoolEvent) -> Result<(), String> {
        match event {
            PoolEvent::Snapshot(snap) => {
                self.apply_snapshot(snap);
            }
            PoolEvent::AccountUpdated(acc) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = guard.snapshot.accounts.iter_mut().find(|a| a.id == acc.id)
                {
                    *existing = acc;
                } else {
                    guard.snapshot.accounts.push(acc);
                }
            }
            PoolEvent::LeaseAcquired(lease) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let leases = &mut guard.snapshot.leases;
                leases.retain(|old| !(old.token == lease.token && old.host_id == lease.host_id));
                leases.push(lease);
            }
            PoolEvent::LeaseReleased { token, session_id } => {
                self.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .snapshot
                    .leases
                    .retain(|old| old.token != token || old.session_id != session_id);
            }
            PoolEvent::UsageObserved {
                account_id, usage, ..
            } => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(account) = guard
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|a| a.id == account_id)
                {
                    account.usage = Some(usage);
                }
            }
            PoolEvent::TaskUpdated(task) => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let tasks = self.live_tasks(&mut guard)?;
                if let Some(existing) = tasks.iter_mut().find(|existing| existing.id == task.id) {
                    *existing = task;
                } else {
                    tasks.push(task);
                }
            }
            PoolEvent::TaskRemoved { task_id } => {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                self.live_tasks(&mut guard)?
                    .retain(|task| task.id != task_id);
            }
            _ => {}
        }
        Ok(())
    }

    fn live_tasks<'a>(&self, state: &'a mut CoreInner) -> Result<&'a mut Vec<TaskRecord>, String> {
        if state.live_tasks.is_none() {
            state.live_tasks = Some(self.db.list_tasks()?);
        }
        Ok(state.live_tasks.as_mut().expect("initialized above"))
    }

    /// Replaces the client projection without publishing a remote snapshot as local edits.
    pub fn replace_tasks(&self, tasks: Vec<TaskRecord>) -> Result<(), String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_tasks = Some(tasks);
        Ok(())
    }

    /// Ensures `task.facets["session-art"]` and its `128×128` PNG blob in `_vapor_blobs` exist.
    pub fn ensure_session_art(&self, task: &mut TaskRecord) -> Result<(), String> {
        if !task.facets.contains_key("session-art") {
            let seed = format!(
                "{}:{}",
                task.project,
                if task.title.is_empty() {
                    &task.id
                } else {
                    &task.title
                }
            );
            let icon = generate_procedural_icon_png(&seed, None, 128)?;
            let sha = self
                .db
                .put_blob("image/png", &icon.png_bytes, task.updated_at_secs)?;
            task.facets.insert(
                "session-art".to_string(),
                serde_json::json!({
                    "icon_sha256": sha,
                    "fallback_glyph": icon.fallback_glyph,
                    "accent_hex": icon.accent_hex,
                }),
            );
        }
        Ok(())
    }

    /// Updates the multi-word search filter on `SessionBrowser`.
    pub fn set_search_query(&self, query: impl Into<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.browser.set_query(query);
    }

    pub fn search_query(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .browser
            .query()
            .to_string()
    }

    /// Moves session selection by `delta` (`+1` down, `-1` up), keeping selection stable by ID.
    pub fn move_session_selection(&self, delta: isize) -> Option<String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let CoreInner {
            browser,
            live_tasks,
            ..
        } = &mut *guard;
        let offline;
        let tasks = match live_tasks.as_deref() {
            Some(rows) => rows,
            None => {
                offline = self.db.list_tasks().unwrap_or_default();
                &offline
            }
        };
        browser.move_selection(tasks, delta)
    }

    /// Selects a specific task ID in `SessionBrowser`.
    pub fn select_task(&self, id: Option<String>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.browser.select_task_id(id);
    }

    /// Presents grouped sessions (`Needs you` / `Working` / `Ready` / `Recent`) for `viewport`.
    pub fn present_sessions(&self, viewport: ViewportClass) -> SessionPresentation {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let CoreInner {
            browser,
            live_tasks,
            ..
        } = &mut *guard;
        let offline;
        let tasks = match live_tasks.as_deref() {
            Some(rows) => rows,
            None => {
                offline = self.db.list_tasks().unwrap_or_default();
                &offline
            }
        };
        browser.present(tasks, viewport)
    }

    /// Registers or hot-reloads a TypeScript plugin (`definePlugin({ ... })`).
    pub fn register_ts_plugin(&self, id: &str, ts_source: &str) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ts_engine.register_ts_plugin(id, ts_source)
    }

    /// Lists renderer-backed pages available to this local device.
    pub fn workspace_pages(&self) -> Vec<WorkspacePage> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ts_engine
            .workspace_pages()
    }

    /// Lists loaded TypeScript plugin IDs.
    pub fn list_ts_plugin_ids(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .ts_engine
            .plugin_ids()
    }

    /// Runs `nameTask` across loaded TS plugins (e.g. `@vapor/bonsai-namer`) and stores any generated
    /// `128×128` PNG icon in `_vapor_blobs`.
    pub fn name_task_with_plugins(
        &self,
        ctx_json: &Value,
    ) -> Result<Option<NameTaskOutput>, String> {
        let out = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.ts_engine.evaluate_name_task(ctx_json)?
        };
        if let Some(ref res) = out
            && let Some(art) = res.facets.get("session-art")
            && art.get("icon_sha256").and_then(Value::as_str).is_some()
        {
            let task = ctx_json.get("task");
            let proj = task
                .and_then(|t| t.get("project"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let title_or_id = res
                .title
                .as_deref()
                .or_else(|| task.and_then(|t| t.get("title")).and_then(Value::as_str))
                .or_else(|| task.and_then(|t| t.get("id")).and_then(Value::as_str))
                .unwrap_or("session");
            let seed = format!("{proj}:{title_or_id}");
            if let Ok(icon) = generate_procedural_icon_png(&seed, None, 128) {
                let _ = self.db.put_blob("image/png", &icon.png_bytes, 0);
            }
        }
        Ok(out)
    }

    /// Evaluates registered UI slot lenses (`:before` / `:after` / `:around` / `:replace`) for `slot_id`,
    /// failing open to `default_node` if a user plugin throws or exceeds fuel.
    pub fn evaluate_slot(
        &self,
        slot_id: &str,
        entity_json: &Value,
        default_node: ViewNode,
    ) -> ViewNode {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .ts_engine
            .evaluate_slot(slot_id, entity_json, default_node.clone())
            .unwrap_or(default_node)
    }

    /// Evaluates a declarative workspace page (such as `"forum"` from `@vapor/forum`).
    pub fn evaluate_page(&self, page_id: &str, state_json: &Value) -> Result<ViewNode, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.ts_engine.evaluate_page(page_id, state_json)
    }

    /// Evaluates the `@vapor/forum` page directly from the SQLite Forum snapshot for `project`.
    pub fn present_forum_page(
        &self,
        project: &str,
        focused_thread_id: Option<&str>,
    ) -> Result<(ForumSnapshot, ViewNode, u64), String> {
        let snap = self.db.forum_snapshot(project)?;
        let mut state_val = serde_json::to_value(&snap).map_err(|e| e.to_string())?;
        if let Some(tid) = focused_thread_id {
            state_val["focused_thread_id"] = Value::String(tid.to_string());
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let badge = guard
            .ts_engine
            .evaluate_badge_count("@vapor/forum", &state_val)?;
        let node = guard.ts_engine.evaluate_page("forum", &state_val)?;
        Ok((snap, node, badge))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::time::Duration;
    use vapor_proto::{
        AttentionKind, ForumDecisionStatus, ForumQuestionAudience, ProviderKind, TaskAttention,
        TaskOrigin, TaskState, UiSlotId,
    };

    fn mk_task(id: &str, title: &str, state: TaskState, updated: u64) -> TaskRecord {
        TaskRecord {
            id: id.to_string(),
            prompt: format!("@vapor {title}"),
            title: title.to_string(),
            provider: ProviderKind::Claude,
            cwd: "/Users/dev/src/vapor".to_string(),
            project: "vapor".to_string(),
            rex_session: "vapor".to_string(),
            rex_window: Some("main".to_string()),
            rex_block: Some("blk-1".to_string()),
            account_id: None,
            session_id: None,
            pid: None,
            state,
            headline: "Working".to_string(),
            created_at_secs: 1000,
            updated_at_secs: updated,
            host_id: None,
            tier: None,
            model: None,
            attention: None,
            origin: TaskOrigin::Dispatch,
            title_pinned: false,
            facets: BTreeMap::new(),
        }
    }

    #[test]
    fn bonsai_namer_and_around_slot_lens_wrap_default_slot_in_icon_tile() {
        let core = AppCoreStore::new_in_memory("test-dev").unwrap();
        let mut task = mk_task("t-1", "vapor", TaskState::Working, 100);
        let ctx = serde_json::json!({
            "reason": "terminal_title",
            "task": task,
            "signals": {
                "terminal_title": "✳ Fix router header parsing | vapor",
                "prompt": "@vapor fix router",
                "cwd": "/Users/dev/src/vapor/",
                "state": "working"
            }
        });

        let named = core.name_task_with_plugins(&ctx).unwrap().expect("named");
        assert_eq!(named.title.as_deref(), Some("Fix router header parsing"));
        let art = named.facets.get("session-art").expect("session-art facet");
        let sha = art["icon_sha256"].as_str().expect("icon_sha256");
        assert_eq!(sha.len(), 64);
        // Blob was stored in _vapor_blobs!
        let blob = core.store().get_blob(sha).unwrap().expect("png blob");
        assert_eq!(&blob.data[..8], b"\x89PNG\r\n\x1a\n");

        task.facets = named.facets.clone();
        let default_badge = ViewNode::BadgePill {
            label: "CLAUDE".into(),
            accent_hex: "#e85d2a".into(),
        };
        let wrapped = core.evaluate_slot(
            UiSlotId::SESSION_ROW_LEADING_VISUAL,
            &serde_json::to_value(&task).unwrap(),
            default_badge.clone(),
        );
        match wrapped {
            ViewNode::IconTile {
                icon_sha256,
                child: Some(inner),
                ..
            } => {
                assert_eq!(icon_sha256.as_deref(), Some(sha));
                assert_eq!(*inner, default_badge);
            }
            other => panic!("expected IconTile wrapping DefaultSlot, got {other:?}"),
        }
    }

    #[test]
    fn forum_ts_plugin_renders_sections_threads_and_owner_badge() {
        let core = AppCoreStore::new_in_memory("test-dev").unwrap();
        let (thr, _) = core
            .store()
            .forum_post(
                "vapor",
                None,
                "Unified Store Rollout",
                "coord",
                "Syncing WAL outbox with D1",
                200,
            )
            .unwrap();
        core.store()
            .forum_decide(
                "vapor",
                "Obsidian Tokens",
                "Use #141414 panel across TUI, Mac, and iOS",
                ForumDecisionStatus::Kept,
                "owner",
                205,
            )
            .unwrap();
        core.store()
            .forum_ask_question(
                "vapor",
                ForumQuestionAudience::Owner,
                "worker-a",
                "Approve R2 10GB cap?",
                210,
            )
            .unwrap();

        let (_snap, page_node, badge) = core.present_forum_page("vapor", None).unwrap();
        assert_eq!(badge, 1);
        match page_node {
            ViewNode::SectionList { sections } => {
                assert_eq!(sections.len(), 4);
                assert_eq!(sections[0].items.len(), 1);
                assert_eq!(sections[1].items[0].badge.as_deref(), Some("NEEDS OWNER"));
            }
            other => panic!("expected SectionList, got {other:?}"),
        }

        let (_, thread_node, _) = core.present_forum_page("vapor", Some(&thr.id)).unwrap();
        assert!(matches!(thread_node, ViewNode::ThreadView { .. }));
    }

    #[test]
    fn ts_sandbox_enforces_fuel_cap_memory_cap_zero_io_and_wasi_free_wasm() {
        // 1. Infinite loop killed by instruction fuel cap.
        let inf = TsPluginEngine::eval_ts_to_json(
            "let x: number = 0; while (true) { x++; } x;",
            TsSandboxLimits {
                max_fuel: 500,
                timeout: Duration::from_millis(50),
                max_memory_bytes: 1024 * 1024,
            },
        );
        assert!(inf.unwrap_err().contains("fuel limit"));

        // 2. Runaway allocation killed by memory cap.
        let mem = TsPluginEngine::eval_ts_to_json(
            "const s: string = 'abcdefgh'.repeat(2000); s;",
            TsSandboxLimits {
                max_fuel: 10_000,
                timeout: Duration::from_millis(50),
                max_memory_bytes: 4096,
            },
        );
        assert!(mem.unwrap_err().contains("memory limit"));

        // 3. Zero ambient OS/network globals.
        let globals = TsPluginEngine::eval_ts_to_json(
            "({ fetchType: typeof fetch, processType: typeof process, denoType: typeof Deno })",
            TsSandboxLimits::default(),
        )
        .unwrap();
        assert_eq!(
            globals,
            serde_json::json!({
                "fetchType": "undefined",
                "processType": "undefined",
                "denoType": "undefined"
            })
        );

        // 4. WASI-free pure-compute WASM (`(module (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))`).
        let wasm_add_bytes: Vec<u8> = vec![
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic + v1
            0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, // type (i32,i32)->i32
            0x03, 0x02, 0x01, 0x00, // func 0 -> type 0
            0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00, // export "add"
            0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a,
            0x0b, // local.get 0 + local.get 1
        ];
        let ts_wasm = format!(
            "const bytes: number[] = {:?}; const mod = WebAssembly.instantiate(bytes); mod.instance.exports.add(19, 23);",
            wasm_add_bytes
        );
        let sum = TsPluginEngine::eval_ts_to_json(&ts_wasm, TsSandboxLimits::default()).unwrap();
        assert_eq!(sum, serde_json::json!(42));

        // 5. WASM module with WASI import section is rejected!
        let wasm_with_import: Vec<u8> = vec![
            0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic
            0x02, 0x07, 0x01, 0x01, b'w', 0x01, b'f', 0x00, 0x00, // 1 import -> forbidden!
        ];
        assert!(WasmComputeInstance::instantiate(&wasm_with_import).is_err());
    }

    #[test]
    fn session_browser_selection_stability_worktree_folding_keys_and_c_abi() {
        let core = AppCoreStore::new_in_memory("ffi-dev").unwrap();
        let mut t1 = mk_task("t-1", "Fix auth", TaskState::Waiting, 100);
        t1.attention = Some(TaskAttention {
            kind: AttentionKind::Permission,
            message: "Approve command".into(),
            since_secs: 99,
        });
        let t2 = mk_task("t-2", "Build SQLite", TaskState::Working, 200);
        let t3 = mk_task("t-3", "Ready session", TaskState::Idle, 150);
        core.replace_tasks(vec![t1, t2, t3]).unwrap();

        core.select_task(Some("t-2".into()));
        // Insert a newer task — selected_task_id MUST stay anchored on "t-2"!
        let t4 = mk_task("t-4", "Brand new session", TaskState::Working, 500);
        core.apply_event(PoolEvent::TaskUpdated(t4)).unwrap();
        let pres = core.present_sessions(ViewportClass::from_width_pt(400.0));
        assert_eq!(pres.viewport, ViewportClass::Compact);
        assert_eq!(pres.selected_task_id.as_deref(), Some("t-2"));
        assert_eq!(pres.sections[0].bucket, SessionBucket::NeedsYou);

        core.replace_tasks(Vec::new()).unwrap();
        assert!(
            core.present_sessions(ViewportClass::Compact)
                .selected_task_id
                .is_none()
        );
        assert_eq!(core.store().outbox_len().unwrap(), 0);

        // Worktree folding
        core.set_projects(vec![
            ProjectInfo {
                facets: Default::default(),
                facet_id: String::new(),
                name: "vapor".into(),
                path: "/src/vapor".into(),
                active_rex_session: true,
                host_id: None,
                worktree_of: None,
            },
            ProjectInfo {
                facets: Default::default(),
                facet_id: String::new(),
                name: "vapor-wt-1".into(),
                path: "/work/vapor-wt-1".into(),
                active_rex_session: false,
                host_id: None,
                worktree_of: Some("vapor".into()),
            },
        ]);
        let folded = core.folded_projects();
        assert_eq!(folded.len(), 1);
        assert_eq!(folded[0].worktrees.len(), 1);

        // KeyIntent resolution (`Ctrl+Space` voice dictation, `⌘K` search, `.` menu)
        assert_eq!(
            resolve_key_intent(&KeyStroke {
                key: " ".into(),
                ctrl: true,
                meta: false,
                alt: false,
                shift: false,
                mode: InputMode::Composer,
            }),
            KeyIntent::ToggleVoiceDictation
        );
        assert_eq!(
            resolve_key_intent(&KeyStroke {
                key: "k".into(),
                meta: true,
                ctrl: false,
                alt: false,
                shift: false,
                mode: InputMode::Normal,
            }),
            KeyIntent::OpenSearch
        );

        // C-ABI round-trip smoke check
        unsafe {
            let h = ffi::vapor_core_new(std::ptr::null(), std::ptr::null());
            assert!(!h.is_null());
            let c_pres = ffi::vapor_core_present_sessions_json(h, 800.0);
            assert!(!c_pres.is_null());
            ffi::vapor_core_string_free(c_pres);

            let seed = CString::new("vapor:session-1").unwrap();
            let mut png_len = 0usize;
            let png_ptr = ffi::vapor_core_generate_procedural_icon_png(
                seed.as_ptr(),
                std::ptr::null(),
                128,
                &mut png_len,
            );
            assert!(!png_ptr.is_null() && png_len > 64);
            ffi::vapor_core_bytes_free(png_ptr, png_len);
            ffi::vapor_core_free(h);
        }
    }
}
