//! Stable `extern "C"` FFI bridge for `VaporMacCore`, `VaporApp`, and `VaporIOS` (`ffi.rs`).
//!
//! Pairs directly with `include/vapor_app_core.h` and `swift/VaporAppCore.swift` so Swift targets
//! on macOS, iOS Simulator/Device, and `swift:6.0-jammy` Linux link `libvapor_app_core.a` with
//! zero external codegen tools or scaffolding bloat.

use std::ffi::{CStr, CString, c_char};
use std::path::Path;
use std::ptr;

use serde_json::Value;
use vapor_proto::{PoolEvent, PoolSnapshot, TaskRecord, ViewNode, ViewportClass};

use crate::AppCoreStore;
use crate::icons::generate_procedural_icon_png;
use crate::presenter::{KeyStroke, resolve_key_intent};

/// Opaque handle owning a thread-safe [`AppCoreStore`] for C/Swift callers.
pub struct VaporCoreHandle {
    store: AppCoreStore,
}

fn cstr_opt(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        None
    } else {
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

fn into_c_string(s: String) -> *mut c_char {
    CString::new(s)
        .unwrap_or_else(|_| CString::new("{}").expect("valid fallback json"))
        .into_raw()
}

/// Creates a new [`VaporCoreHandle`] backed by `db_path` (or `:memory:` when `db_path` is NULL/empty).
///
/// # Safety
/// If non-null, `db_path` and `device_id` must point to valid NUL-terminated UTF-8 C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_new(
    db_path: *const c_char,
    device_id: *const c_char,
) -> *mut VaporCoreHandle {
    let dev = cstr_opt(device_id).unwrap_or_else(|| "swift-surface".to_string());
    let store_res = match cstr_opt(db_path).filter(|s| !s.trim().is_empty()) {
        Some(path) => AppCoreStore::open(Path::new(&path), &dev),
        None => AppCoreStore::new_in_memory(&dev),
    };
    match store_res {
        Ok(store) => Box::into_raw(Box::new(VaporCoreHandle { store })),
        Err(_) => ptr::null_mut(),
    }
}

/// Frees a [`VaporCoreHandle`] previously returned by `vapor_core_new`.
///
/// # Safety
/// `handle` must be either NULL or a valid pointer returned by `vapor_core_new` that has not yet been freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_free(handle: *mut VaporCoreHandle) {
    if !handle.is_null() {
        unsafe {
            drop(Box::from_raw(handle));
        }
    }
}

/// Frees a NUL-terminated string returned by any `vapor_core_*_json` function.
///
/// # Safety
/// `ptr` must be NULL or a pointer returned by this crate's `into_c_string`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_string_free(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            drop(CString::from_raw(ptr));
        }
    }
}

/// Frees a byte buffer returned by `vapor_core_generate_procedural_icon_png`.
///
/// # Safety
/// `ptr` and `len` must match an allocation returned by `vapor_core_generate_procedural_icon_png`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_bytes_free(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        unsafe {
            drop(Vec::from_raw_parts(ptr, len, len));
        }
    }
}

/// Replaces the current `PoolSnapshot` from JSON.
///
/// # Safety
/// `handle` and `snapshot_json` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_apply_snapshot_json(
    handle: *mut VaporCoreHandle,
    snapshot_json: *const c_char,
) -> bool {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return false;
    };
    let Some(raw) = cstr_opt(snapshot_json) else {
        return false;
    };
    let Ok(snap) = serde_json::from_str::<PoolSnapshot>(&raw) else {
        return false;
    };
    h.store.apply_snapshot(snap);
    true
}

/// Applies an incremental `PoolEvent` JSON frame (`snapshot`, `task_updated`, `task_removed`, etc.).
///
/// # Safety
/// `handle` and `event_json` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_apply_event_json(
    handle: *mut VaporCoreHandle,
    event_json: *const c_char,
) -> bool {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return false;
    };
    let Some(raw) = cstr_opt(event_json) else {
        return false;
    };
    let Ok(ev) = serde_json::from_str::<PoolEvent>(&raw) else {
        return false;
    };
    h.store.apply_event(ev).is_ok()
}

/// Replaces or seeds the active task list from JSON (`Vec<TaskRecord>`).
///
/// # Safety
/// `handle` and `tasks_json` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_set_tasks_json(
    handle: *mut VaporCoreHandle,
    tasks_json: *const c_char,
) -> bool {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return false;
    };
    let Some(raw) = cstr_opt(tasks_json) else {
        return false;
    };
    let Ok(tasks) = serde_json::from_str::<Vec<TaskRecord>>(&raw) else {
        return false;
    };
    h.store.replace_tasks(tasks).is_ok()
}

/// Updates the active multi-word search filter on `SessionBrowser`.
///
/// # Safety
/// `handle` and `query` must be valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_set_search_query(
    handle: *mut VaporCoreHandle,
    query: *const c_char,
) -> bool {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return false;
    };
    h.store
        .set_search_query(cstr_opt(query).unwrap_or_default());
    true
}

/// Presents grouped sessions (`Needs you` / `Working` / `Ready` / `Recent`) and `ViewportClass`
/// (`< 620pt` -> `Compact`, `>= 620pt` -> `Regular`) as JSON. Caller frees with `vapor_core_string_free`.
///
/// # Safety
/// `handle` must be a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_present_sessions_json(
    handle: *mut VaporCoreHandle,
    viewport_width_pt: f32,
) -> *mut c_char {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let vp = ViewportClass::from_width_pt(viewport_width_pt);
    let pres = h.store.present_sessions(vp);
    let json = serde_json::to_string(&pres).unwrap_or_else(|_| "{}".to_string());
    into_c_string(json)
}

/// Projects a complete snapshot without opening a database or initializing a plugin runtime.
///
/// # Safety
/// The strings must be valid, NUL-terminated UTF-8, or NULL. Free results with
/// `vapor_core_string_free`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_project_sessions_json(
    tasks_json: *const c_char,
    query: *const c_char,
    viewport_width_pt: f32,
) -> *mut c_char {
    let Some(tasks) =
        cstr_opt(tasks_json).and_then(|json| serde_json::from_str::<Vec<TaskRecord>>(&json).ok())
    else {
        return ptr::null_mut();
    };
    let mut browser = crate::SessionBrowser::new();
    browser.set_query(cstr_opt(query).unwrap_or_default());
    let projection = browser.present(&tasks, ViewportClass::from_width_pt(viewport_width_pt));
    serde_json::to_string(&projection)
        .map(into_c_string)
        .unwrap_or(ptr::null_mut())
}

/// Evaluates all registered TypeScript UI slot lenses (`:before`, `:after`, `:around`, `:replace`)
/// for `slot_id` and returns the resulting `ViewNode` JSON.
///
/// # Safety
/// Pointers must be valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_evaluate_slot_json(
    handle: *mut VaporCoreHandle,
    slot_id: *const c_char,
    entity_json: *const c_char,
    default_node_json: *const c_char,
) -> *mut c_char {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let slot = cstr_opt(slot_id).unwrap_or_default();
    let entity: Value = cstr_opt(entity_json)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let default_node: ViewNode = cstr_opt(default_node_json)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(ViewNode::DefaultSlot);
    let out = h.store.evaluate_slot(&slot, &entity, default_node);
    let json = serde_json::to_string(&out).unwrap_or_else(|_| r#"{"kind":"default_slot"}"#.into());
    into_c_string(json)
}

/// Evaluates a declarative plugin page (`pages[page_id].render(state)`) and returns `ViewNode` JSON.
///
/// # Safety
/// Pointers must be valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_evaluate_page_json(
    handle: *mut VaporCoreHandle,
    page_id: *const c_char,
    state_json: *const c_char,
) -> *mut c_char {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return ptr::null_mut();
    };
    let page = cstr_opt(page_id).unwrap_or_default();
    let state: Value = cstr_opt(state_json)
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Object(Default::default()));
    match h.store.evaluate_page(&page, &state) {
        Ok(node) => into_c_string(serde_json::to_string(&node).unwrap_or_else(|_| "{}".into())),
        Err(err) => into_c_string(
            serde_json::json!({ "kind": "status_banner", "tone": "error", "message": err })
                .to_string(),
        ),
    }
}

/// Resolves a platform [`KeyStroke`] JSON into a [`crate::presenter::KeyIntent`] JSON.
///
/// # Safety
/// `key_json` must be a valid NUL-terminated UTF-8 string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_resolve_key_json(key_json: *const c_char) -> *mut c_char {
    let Some(raw) = cstr_opt(key_json) else {
        return into_c_string(r#"{"intent":"noop"}"#.to_string());
    };
    let Ok(stroke) = serde_json::from_str::<KeyStroke>(&raw) else {
        return into_c_string(r#"{"intent":"noop"}"#.to_string());
    };
    let intent = resolve_key_intent(&stroke);
    into_c_string(serde_json::to_string(&intent).unwrap_or_else(|_| r#"{"intent":"noop"}"#.into()))
}

/// Compiles and registers a zero-build `.ts` plugin on `handle`. Returns `{"ok":true}` or `{"ok":false,"error":"..."}`.
///
/// # Safety
/// Pointers must be valid NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_register_ts_plugin(
    handle: *mut VaporCoreHandle,
    plugin_id: *const c_char,
    ts_source: *const c_char,
) -> *mut c_char {
    let Some(h) = (unsafe { handle.as_ref() }) else {
        return into_c_string(r#"{"ok":false,"error":"null handle"}"#.to_string());
    };
    let id = cstr_opt(plugin_id).unwrap_or_default();
    let src = cstr_opt(ts_source).unwrap_or_default();
    match h.store.register_ts_plugin(&id, &src) {
        Ok(()) => into_c_string(r#"{"ok":true}"#.to_string()),
        Err(err) => into_c_string(serde_json::json!({ "ok": false, "error": err }).to_string()),
    }
}

/// Generates a deterministic `size_px × size_px` procedural PNG icon and writes its byte length to `out_len`.
/// Caller frees the returned buffer with `vapor_core_bytes_free(ptr, len)`.
///
/// # Safety
/// `seed_text` must be a valid C string and `out_len` must be a valid writable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vapor_core_generate_procedural_icon_png(
    seed_text: *const c_char,
    accent_hex: *const c_char,
    size_px: u32,
    out_len: *mut usize,
) -> *mut u8 {
    if out_len.is_null() {
        return ptr::null_mut();
    }
    let seed = cstr_opt(seed_text).unwrap_or_default();
    let accent = cstr_opt(accent_hex);
    match generate_procedural_icon_png(&seed, accent.as_deref(), size_px) {
        Ok(icon) => {
            let mut boxed = icon.png_bytes.into_boxed_slice();
            let len = boxed.len();
            let ptr = boxed.as_mut_ptr();
            std::mem::forget(boxed);
            unsafe {
                *out_len = len;
            }
            ptr
        }
        Err(_) => {
            unsafe {
                *out_len = 0;
            }
            ptr::null_mut()
        }
    }
}
