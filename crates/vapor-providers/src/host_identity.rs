//! Persistent local installation identity shared by the CLI and daemon.
//! This is a host identity, separate from provider-account subjects and display names.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use vapor_proto::HostId;

/// Returns the host identity path, retained across cloud sign-in and sign-out.
pub fn host_id_path(home: &Path) -> PathBuf {
    home.join(".config/vapor/host-id")
}

fn cloud_config_path(home: &Path) -> PathBuf {
    home.join(".config/vapor/cloud.json")
}

fn load_legacy_host_id(home: &Path) -> Option<String> {
    use std::io::Read;
    #[derive(Deserialize)]
    struct LegacyIdentity {
        host_id: Option<String>,
    }
    let file = std::fs::File::open(cloud_config_path(home)).ok()?;
    let identity: LegacyIdentity = serde_json::from_reader(file.take(16 * 1024)).ok()?;
    identity.host_id
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_' | b'.' | b':'))
}

fn read_id(path: &Path) -> std::io::Result<HostId> {
    use std::io::Read;
    let mut raw = String::new();
    std::fs::File::open(path)?
        .take(512)
        .read_to_string(&mut raw)?;
    let id = raw.trim();
    if !valid_id(id) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid persisted Vapor host identity",
        ));
    }
    Ok(HostId(id.to_string()))
}

/// The identity of this installation if it has one, without creating it. A daemon creates
/// it when it first starts, so a process that finds none is not on a daemon's machine.
#[must_use]
pub fn load_host_id(home: &Path) -> Option<HostId> {
    read_id(&host_id_path(home)).ok()
}

/// Stable machine identity lives independently of account sign-in and display name.
/// Existing enrolled IDs migrate once so their device-token binding remains valid.
pub fn load_or_create_host_id(home: &Path) -> std::io::Result<HostId> {
    use std::io::Write;
    let parent = home.join(".config/vapor");
    let path = host_id_path(home);
    match read_id(&path) {
        Ok(id) => return Ok(id),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    std::fs::create_dir_all(&parent)?;
    let id = load_legacy_host_id(home)
        .filter(|id| valid_id(id))
        .unwrap_or_else(|| format!("host_{:032x}", rand::random::<u128>()));
    let temporary = parent.join(format!(
        ".host-id.{}.{:032x}",
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut owned_temporary = false;
    let result = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        owned_temporary = true;
        writeln!(file, "{id}")?;
        file.sync_all()?;
        // Linking a complete file publishes it atomically without replacing another
        // process's identity if two daemon launches race at first install.
        std::fs::hard_link(&temporary, &path)
    })();
    if owned_temporary {
        let _ = std::fs::remove_file(&temporary);
    }
    match result {
        Ok(()) => Ok(HostId(id)),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => read_id(&path),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_named_hosts_get_distinct_persisted_install_ids_and_restart_stable() {
        let root = std::env::temp_dir().join(format!(
            "vapor-host-identity-{:032x}",
            rand::random::<u128>()
        ));
        let first_home = root.join("first/MacBook-Pro");
        let second_home = root.join("second/MacBook-Pro");
        assert_eq!(load_host_id(&first_home), None);
        assert!(
            !host_id_path(&first_home).exists(),
            "looking for an identity never creates one"
        );
        let first = load_or_create_host_id(&first_home).unwrap();
        assert_eq!(load_host_id(&first_home), Some(first.clone()));
        let second = load_or_create_host_id(&second_home).unwrap();
        assert_ne!(first, second);
        assert_eq!(load_or_create_host_id(&first_home).unwrap(), first);
        assert_eq!(load_or_create_host_id(&second_home).unwrap(), second);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(first_home.join(".config/vapor/host-id"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_first_launches_publish_one_complete_host_identity() {
        let home = std::sync::Arc::new(
            std::env::temp_dir().join(format!("vapor-host-race-{:032x}", rand::random::<u128>())),
        );
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let home = home.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create_host_id(&home).unwrap()
                })
            })
            .collect();
        let ids: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(ids.iter().all(|id| id == &ids[0]));
        std::fs::remove_dir_all(&*home).unwrap();
    }

    #[test]
    fn enrolled_host_identity_migrates_once_and_survives_signout() {
        let home = std::env::temp_dir().join(format!(
            "vapor-host-migration-{:032x}",
            rand::random::<u128>()
        ));
        let config = cloud_config_path(&home);
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(
            &config,
            r#"{"relay_url":"https://vapor.town","token":"fixture","host_id":"host-enrolled"}"#,
        )
        .unwrap();
        assert_eq!(load_or_create_host_id(&home).unwrap().0, "host-enrolled");
        std::fs::remove_file(config).unwrap();
        assert_eq!(load_or_create_host_id(&home).unwrap().0, "host-enrolled");
        std::fs::remove_dir_all(home).unwrap();
    }
}
