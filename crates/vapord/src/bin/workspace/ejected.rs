//! Synchronize a user's edits to the built-in TS lenses. The private author key remains beside
//! the local database, outside every replicated table and plugin directory.
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use vapor_app_core::TsPluginEngine;
use vapor_proto::PluginPermissions;
use vapor_store::{
    SignedPackage, VaporStore, generate_ed25519_keypair, hex_encode, publisher_from_key,
    sign_plugin_bundle,
};

fn author(db_path: &Path) -> Result<(Vec<u8>, String), String> {
    let path = db_path.with_file_name("plugin-author.pk8");
    let read = || {
        OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(&path)
    };
    let file = match read() {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let (secret, publisher) = generate_ed25519_keypair()?;
            let temporary = path.with_file_name(format!(".plugin-author-{publisher}.tmp"));
            let mut fresh = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
                .map_err(|e| e.to_string())?;
            let write = (|| {
                fresh.write_all(&secret)?;
                fresh.sync_all()?;
                match fs::hard_link(&temporary, &path) {
                    Ok(()) => File::open(
                        path.parent()
                            .ok_or_else(|| std::io::Error::other("missing author directory"))?,
                    )?
                    .sync_all(),
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(()),
                    Err(e) => Err(e),
                }
            })();
            let _ = fs::remove_file(&temporary);
            write.map_err(|e| e.to_string())?;
            read().map_err(|e| e.to_string())?
        }
        Err(e) => return Err(e.to_string()),
    };
    let info = file.metadata().map_err(|e| e.to_string())?;
    // SAFETY: geteuid has no preconditions.
    if !info.is_file()
        || info.uid() != unsafe { nix::libc::geteuid() }
        || info.mode() & 0o077 != 0
        || info.len() > 2048
    {
        return Err("local plugin author key must be a private regular file".into());
    }
    let mut secret = Vec::new();
    file.take(2049)
        .read_to_end(&mut secret)
        .map_err(|e| e.to_string())?;
    let publisher = publisher_from_key(&secret)?;
    Ok((secret, publisher))
}

pub fn publish(db: &VaporStore, db_path: &Path, root: &Path) {
    for (name, builtin) in [
        ("bonsai-namer", vapor_app_core::BONSAI_NAMER_TS),
        ("forum", vapor_app_core::FORUM_PLUGIN_TS),
    ] {
        if publish_one(db, db_path, root, name, builtin).is_err() {
            eprintln!("vapord: could not sync the edited {name} lens");
        }
    }
}

fn publish_one(
    db: &VaporStore,
    db_path: &Path,
    root: &Path,
    name: &str,
    builtin: &str,
) -> Result<(), String> {
    let dir = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(root.join(name))
    {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    // SAFETY: dir remains open and the filename is a fixed NUL-terminated component.
    let descriptor = unsafe {
        nix::libc::openat(
            dir.as_raw_fd(),
            c"plugin.ts".as_ptr(),
            nix::libc::O_RDONLY
                | nix::libc::O_CLOEXEC
                | nix::libc::O_NOFOLLOW
                | nix::libc::O_NONBLOCK,
        )
    };
    if descriptor < 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == ErrorKind::NotFound {
            Ok(())
        } else {
            Err(err.to_string())
        };
    }
    // SAFETY: openat returned a fresh owned descriptor.
    let file = unsafe { File::from_raw_fd(descriptor) };
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("not a source file".into());
    }
    let mut source = String::new();
    file.take(256 * 1024 + 1)
        .read_to_string(&mut source)
        .map_err(|e| e.to_string())?;
    if source.len() > 256 * 1024 {
        return Err("source exceeds limit".into());
    }
    let digest = hex_encode(&Sha256::digest(source.as_bytes()));
    // The packager also binds the full SHA-256 and Ed25519 signature.
    let version = format!("0.0.0+{}", &digest[..32]);
    let seen = db.last_ejected_version(name)?;
    if seen.as_ref() == Some(&version) || (source == builtin && seen.is_none()) {
        return Ok(());
    }
    // Check the TypeScript descriptor before creating a private author key.
    let parent = format!("@vapor/{name}");
    let mut engine = TsPluginEngine::new();
    engine.register_ts_plugin(&parent, &source)?;
    let mut permissions = match name {
        "forum" => PluginPermissions {
            facets_read: vec!["@vapor/forum".into()],
            ui_slots: vec!["workspace.pages".into()],
            ..Default::default()
        },
        "bonsai-namer" => PluginPermissions {
            ui_slots: vec!["name_task".into()],
            facets_read: vec!["session-art".into()],
            facets_write: vec!["session-art".into()],
            ml: vec!["llm.local".into(), "image.icon".into()],
            ..Default::default()
        },
        _ => return Err("unknown ejected source".into()),
    };
    permissions.ui_slots.extend(
        engine
            .declared_slots(&parent)
            .iter()
            .filter(|slot| vapor_proto::UiSlotId::SESSION_SLOTS.contains(&slot.as_str()))
            .cloned(),
    );
    permissions.ui_slots.sort();
    permissions.ui_slots.dedup();
    let (secret, publisher) = author(db_path)?;
    let id = format!("local/{publisher}-{name}");
    let signature = sign_plugin_bundle(&secret, &id, &version, source.as_bytes(), &permissions)?;
    db.publish_ejected_package(
        &SignedPackage {
            id,
            version,
            permissions,
            source,
            signature,
        },
        &publisher,
        vapord::DaemonState::now_secs(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use vapor_proto::{SyncChange, ViewNode};
    #[test]
    fn invalid_author_fifo_cannot_stall_other_workspace_writes() {
        use std::os::unix::ffi::OsStrExt;
        let root = std::env::temp_dir().join(format!(
            "vapor-fifo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(root.join("forum")).unwrap();
        let fifo =
            std::ffi::CString::new(root.join("plugin-author.pk8").as_os_str().as_bytes()).unwrap();
        // SAFETY: mkfifo creates a test-owned named pipe in the fresh fixture directory.
        assert_eq!(unsafe { nix::libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let db_path = root.join("db");
        let db = VaporStore::open(&db_path, "local").unwrap();
        fs::write(
            root.join("forum/plugin.ts"),
            format!("{}\n// deliberate edit", vapor_app_core::FORUM_PLUGIN_TS),
        )
        .unwrap();
        let start = std::time::Instant::now();
        publish(&db, &db_path, &root);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
        db.forum_post("demo", None, "Smoke", "fixture", "other data", 1)
            .unwrap();
        assert_eq!(db.pending_outbox_ops(8).unwrap().len(), 2);
        drop(db);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_local_edit_becomes_a_reviewable_scoped_lens_on_another_device() {
        let root = std::env::temp_dir().join(format!(
            "vapor-lens-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let dir = root.join("bonsai-namer");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("plugin.ts");
        let database = root.join("vapor.db");
        let left = VaporStore::open(&database, "editor").unwrap();
        let viewer_path = root.join("viewer.db");
        let right = VaporStore::open(&viewer_path, "viewer").unwrap();
        let builtin = vapor_app_core::BONSAI_NAMER_TS;
        fs::write(&file, builtin).unwrap();
        publish_one(&left, &database, &root, "bonsai-namer", builtin).unwrap();
        assert!(!root.join("plugin-author.pk8").exists());
        let source = r##"export default definePlugin({ id:"@vapor/bonsai-namer",slots:{"session.row.title":{mode:"replace",render(){return {kind:"badge_pill",label:"Personal",accent_hex:"#ffcc00"}}}}})"##;
        fs::write(&file, source).unwrap();
        publish_one(&left, &database, &root, "bonsai-namer", builtin).unwrap();
        let op = left.pending_outbox_ops(1).unwrap().remove(0);
        assert_eq!(
            fs::metadata(root.join("plugin-author.pk8")).unwrap().mode() & 0o777,
            0o600
        );
        assert!(left.pending_plugin_offers().unwrap().is_empty());
        let change = SyncChange {
            server_seq: 1,
            namespace: op.namespace,
            table: op.table,
            pk: op.pk,
            op: op.op,
            hlc: op.hlc,
            fence: 0,
            changed_cols: vec!["package".into()],
            col_hlcs: Default::default(),
            envelope: op.envelope,
            device_id: None,
        };
        right.apply_remote_changes(&[change], 1).unwrap();
        assert!(right.list_registered_plugins().unwrap().is_empty());
        let offer = right.pending_plugin_offers().unwrap().remove(0);
        assert_eq!(offer.package.permissions.ml, ["llm.local", "image.icon"]);
        let bytes = right
            .plugin_offer_bytes(&offer.package.id, &offer.sha256)
            .unwrap()
            .unwrap();
        let (installed, _) = right
            .install_signed_package(&bytes, &offer.publisher, true, 2)
            .unwrap();
        let mut engine = TsPluginEngine::new();
        engine.register_installed_plugin(&installed).unwrap();
        assert!(
            matches!(engine.evaluate_slot("session.row.title",&serde_json::json!({}),ViewNode::DefaultSlot).unwrap(),ViewNode::BadgePill{label,..} if label=="Personal")
        );
        left.ack_pushed_ops(op.local_seq).unwrap();
        publish_one(&left, &database, &root, "bonsai-namer", builtin).unwrap();
        assert_eq!(left.outbox_len().unwrap(), 0);
        fs::write(&file, builtin).unwrap();
        publish_one(&left, &database, &root, "bonsai-namer", builtin).unwrap();
        assert_eq!(left.outbox_len().unwrap(), 1);
        let forum = root.join("forum");
        fs::create_dir(&forum).unwrap();
        fs::write(
            forum.join("plugin.ts"),
            concat!(
                "export default definePlugin({id:'@vapor/forum',",
                "pages:{forum:{render(){return {kind:'default_slot'}}}}})"
            ),
        )
        .unwrap();
        publish_one(
            &left,
            &database,
            &root,
            "forum",
            vapor_app_core::FORUM_PLUGIN_TS,
        )
        .unwrap();
        let rows = left.pending_outbox_ops(8).unwrap();
        let forum_package = rows
            .iter()
            .filter_map(|r| r.envelope["package"]["json"].as_str())
            .map(|raw| serde_json::from_str::<SignedPackage>(raw).unwrap())
            .find(|p| p.id.ends_with("-forum"))
            .expect("signed Forum offer");
        assert_eq!(forum_package.permissions.facets_read, ["@vapor/forum"]);
        assert!(forum_package.permissions.ml.is_empty());
        let raw = serde_json::to_vec(&forum_package).unwrap();
        let (publisher, _) = vapor_store::personal_lens_parent(&forum_package.id).unwrap();
        let (approved, _) = right
            .install_signed_package(&raw, publisher, true, 3)
            .unwrap();
        drop(right);
        let reopened = vapor_app_core::AppCoreStore::open(&viewer_path, "viewer").unwrap();
        let page = reopened
            .workspace_pages()
            .into_iter()
            .find(|p| p.id == "forum")
            .unwrap();
        assert_eq!(page.plugin_id, forum_package.id);
        assert!(matches!(
            reopened
                .evaluate_page("forum", &serde_json::json!({}))
                .unwrap(),
            ViewNode::DefaultSlot
        ));
        let mut scoped = TsPluginEngine::new();
        scoped
            .register_ts_plugin("@vapor/forum", vapor_app_core::FORUM_PLUGIN_TS)
            .unwrap();
        let mut denied = approved.clone();
        denied.approved_permissions.facets_read.clear();
        scoped.register_installed_plugin(&denied).unwrap();
        assert_eq!(scoped.workspace_pages()[0].plugin_id, "@vapor/forum");
        denied.approved_permissions.facets_read.push("*".into());
        assert!(scoped.register_installed_plugin(&denied).is_err());
        let other = vapor_app_core::AppCoreStore::new_in_memory("another-device").unwrap();
        assert_eq!(other.workspace_pages()[0].plugin_id, "@vapor/forum");
        drop(left);
        fs::remove_dir_all(&root).unwrap();
    }
}
