//! Single-request desktop host for approved TypeScript workspace presenters.
#[cfg(unix)]
#[path = "workspace/ejected.rs"]
mod ejected;
#[path = "workspace/native_helper.rs"]
mod native_helper;
#[path = "workspace/relay_stream.rs"]
mod relay_stream;
#[path = "workspace/surface_session.rs"]
mod surface_session;
#[path = "workspace/sync.rs"]
mod sync_worker;

#[path = "workspace/registry.rs"]
mod registry;
use std::io::{self, Read};
use vapor_app_core::TsPluginEngine;
use vapord::plugin_host::{RenderAction, RenderRequest};

fn main() -> Result<(), String> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.first().is_some_and(|a| a == "--native-helper") {
        return native_helper::run(&args[1..]);
    }
    if args.first().is_some_and(|arg| arg == "--surface-session") {
        if args.len() > 2 {
            return Err("unexpected surface session argument".into());
        }
        return surface_session::run(args.get(1).map(String::as_str));
    }
    if args == ["--relay-stream"] {
        return relay_stream::run();
    }
    if !args.is_empty() && args != ["--sync-exchange"] && args != ["--registry-exchange"] {
        return manage_bundle(&args);
    }
    let mut input = Vec::new();
    let limit = 4 * 1024 * 1024;
    io::stdin()
        .take(limit + 1)
        .read_to_end(&mut input)
        .map_err(|e| e.to_string())?;
    if input.len() > limit as usize {
        return Err("projection input too large".into());
    }
    if args == ["--registry-exchange"] {
        return registry::execute(&input);
    }
    if args == ["--sync-exchange"] {
        return sync_worker::execute(&input);
    }
    let request: RenderRequest = serde_json::from_slice(&input).map_err(|e| e.to_string())?;
    if let RenderAction::Icon { seed } = &request.action {
        use base64::Engine;
        let icon = vapor_app_core::generate_procedural_icon_png(seed, None, 128)?;
        let result = serde_json::json!({"png":base64::engine::general_purpose::STANDARD.encode(&icon.png_bytes),
            "accent_hex":icon.accent_hex,"fallback_glyph":icon.fallback_glyph,"generator":"procedural"});
        return serde_json::to_writer(io::stdout().lock(), &result).map_err(|e| e.to_string());
    }
    let mut engine = TsPluginEngine::new();
    for (name, builtin) in [
        ("bonsai-namer", vapor_app_core::BONSAI_NAMER_TS),
        ("forum", vapor_app_core::FORUM_PLUGIN_TS),
    ] {
        let id = format!("@vapor/{name}");
        let local = std::env::var_os("VAPOR_LOCAL_PLUGIN_DIR").and_then(|dir| {
            let file = std::fs::File::open(std::path::Path::new(&dir).join(name).join("plugin.ts"))
                .ok()?;
            let mut source = String::new();
            file.take(256 * 1024 + 1).read_to_string(&mut source).ok()?;
            Some(source)
        });
        if local.is_none_or(|source| engine.register_ts_plugin(&id, &source).is_err()) {
            engine.register_ts_plugin(&id, builtin)?;
        }
    }
    for plugin in &request.plugins {
        engine.register_installed_plugin(plugin)?;
    }
    let out = match request.action {
        RenderAction::Icon { .. } => unreachable!(),
        RenderAction::WorkspacePages => serde_json::to_value(engine.workspace_pages()),
        RenderAction::WorkspacePage { id, owner, forum } => {
            use vapord::plugin_host::WorkspacePageLookup;
            let pages = engine.workspace_pages();
            let result = match pages.iter().find(|p| p.id == id) {
                None => WorkspacePageLookup::Missing,
                Some(current)
                    if owner
                        .as_ref()
                        .is_some_and(|expected| expected != &current.plugin_id) =>
                {
                    WorkspacePageLookup::OwnerChanged
                }
                Some(current) => {
                    // The core catalog reserves `forum` for the bundled publisher or a signed
                    // personal Forum fork with this device's explicit @vapor/forum read grant.
                    let input = if id == "forum" && owner.as_ref() == Some(&current.plugin_id) {
                        serde_json::to_value(forum).map_err(|error| error.to_string())?
                    } else {
                        serde_json::json!({"page_id":id})
                    };
                    WorkspacePageLookup::Found(engine.evaluate_page(&id, &input)?)
                }
            };
            serde_json::to_value(result)
        }
        RenderAction::Name { context } => {
            serde_json::to_value(engine.evaluate_name_task(&context)?)
        }
        RenderAction::Page { page, state } => {
            serde_json::to_value(engine.evaluate_page(&page, &state)?)
        }
        RenderAction::SessionSlots { slots, rows } => {
            use vapor_proto::{UiSlotId, ViewNode};
            if rows.len() > 129
                || slots.len() > UiSlotId::SESSION_SLOTS.len()
                || slots
                    .iter()
                    .any(|s| !UiSlotId::SESSION_SLOTS.contains(&s.as_str()))
            {
                return Err("invalid session slot batch".into());
            }
            let mut projected = serde_json::Map::new();
            for (id, entity) in rows {
                let mut lenses = serde_json::Map::new();
                for slot in &slots {
                    if id.is_empty() && !slot.starts_with("composer.") {
                        continue;
                    }
                    let node = engine.evaluate_slot(slot, &entity, ViewNode::DefaultSlot)?;
                    if node != ViewNode::DefaultSlot {
                        lenses.insert(
                            slot.clone(),
                            serde_json::to_value(node).map_err(|e| e.to_string())?,
                        );
                    }
                }
                projected.insert(id, lenses.into());
            }
            Ok(projected.into())
        }
        RenderAction::Slots { slot, rows } => {
            if rows.len() > 128 {
                return Err("slot batch too large".into());
            }
            let nodes = rows
                .into_iter()
                .map(|(entity, default)| engine.evaluate_slot(&slot, &entity, default))
                .collect::<Result<Vec<_>, _>>()?;
            serde_json::to_value(nodes)
        }
    }
    .map_err(|e| e.to_string())?;
    serde_json::to_writer(io::stdout().lock(), &out).map_err(|e| e.to_string())
}

fn manage_bundle(args: &[String]) -> Result<(), String> {
    let [action, path, public_key, rest @ ..] = args else {
        return Err(
            "usage: vapor plugin <inspect|install> <file.vpkg> <publisher-public-key> [--approve]"
                .into(),
        );
    };
    if !matches!(action.as_str(), "install" | "inspect")
        || !(rest.is_empty() || (action == "install" && rest == ["--approve"]))
    {
        return Err("invalid bundle command".into());
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(512 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(|e| e.to_string())?;
    if data.len() > 512 * 1024 {
        return Err("bundle too large".into());
    }
    let b: vapor_store::SignedPackage = serde_json::from_slice(&data).map_err(|e| e.to_string())?;
    if b.id.starts_with("@vapor/") && public_key != vapor_store::FIRST_PARTY_PUBLISHER.trim() {
        return Err("reserved first-party plugin identity".into());
    }
    vapor_store::verify_plugin_bundle_ed25519(
        public_key,
        &b.signature,
        &b.id,
        &b.version,
        b.source.as_bytes(),
        &b.permissions,
    )?;
    TsPluginEngine::new().register_ts_plugin(&b.id, &b.source)?;
    let home = std::env::var_os("HOME").ok_or("missing home directory")?;
    let path = vapor_store::default_vapor_db_path(std::path::Path::new(&home));
    let db = vapor_store::VaporStore::open(&path, "bundle-installer")?;
    let current = db
        .list_registered_plugins()?
        .into_iter()
        .find(|p| p.plugin_id == b.id);
    if current
        .as_ref()
        .is_some_and(|p| !p.signer_pubkey_hex.eq_ignore_ascii_case(public_key))
    {
        return Err("publisher mismatch".into());
    }
    let diff = vapor_store::diff_plugin_permissions(
        current.as_ref().map(|p| &p.approved_permissions),
        &b.permissions,
    );
    println!(
        "{}",
        serde_json::json!({"id":b.id,"version":b.version,"publisher":public_key,"added_permissions":diff})
    );
    if action == "install" {
        db.install_signed_package(
            &data,
            public_key,
            !rest.is_empty(),
            vapord::DaemonState::now_secs(),
        )?;
    }
    Ok(())
}
