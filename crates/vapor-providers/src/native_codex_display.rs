//! Ephemeral identity for the local account list. Credential files are only stat'ed.
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use vapor_proto::{AccountId, AccountRecord, ProviderKind};

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProfileStamp {
    length: u64,
    modified: SystemTime,
    #[cfg(unix)]
    file: (u64, u64),
}
impl ProfileStamp {
    pub(crate) fn read(path: &Path) -> Option<Self> {
        let meta = path.join("auth.json").symlink_metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            length: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            file: (meta.dev(), meta.ino()),
        })
    }
}

pub struct NativeCodexDisplay {
    id: AccountId,
    profile: PathBuf,
    stamp: ProfileStamp,
    email: String,
    plan: Option<String>,
    observed: u64,
}
impl NativeCodexDisplay {
    pub(crate) fn capture(
        row: &AccountRecord,
        stamp: ProfileStamp,
        email: String,
        plan: Option<String>,
        observed: u64,
    ) -> Option<Self> {
        let profile = PathBuf::from(row.config_dir.as_deref()?);
        if ProfileStamp::read(&profile) != Some(stamp.clone()) {
            return None;
        }
        Some(Self {
            id: row.id.clone(),
            profile,
            stamp,
            email,
            plan,
            observed,
        })
    }
    pub fn present(&self, row: &mut AccountRecord, now: u64) {
        if row.provider != ProviderKind::Codex
            || row.id != self.id
            || row.host_id.is_some()
            || row.pinned_host.is_some()
            || row.config_dir.as_deref().map(Path::new) != Some(&self.profile)
            || !matches!(row.label.as_str(), "Codex (default)" | "Codex (env)")
            || now < self.observed
            || now - self.observed >= 900
            || ProfileStamp::read(&self.profile).as_ref() != Some(&self.stamp)
        {
            return;
        }
        row.label = format!("{} (local)", self.email);
        row.facets.insert("vapor-native-login".into(), serde_json::json!({"email":self.email,"plan":self.plan,"observed_at_secs":self.observed}));
    }
}

/// A directory manager declares this label independently of provider authentication.
pub struct ManagedCodexDisplay {
    id: AccountId,
    label: String,
    observed: u64,
}
impl ManagedCodexDisplay {
    pub fn placeholder(key: &str) -> Option<String> {
        crate::managed_codex::valid_key(key).then(|| format!("Codex work {}", &key[..8]))
    }
    pub fn new(key: &str, label: String, observed: u64) -> Option<Self> {
        Self::placeholder(key)?;
        if label.trim().is_empty() || label.len() > 254 || label.chars().any(char::is_control) {
            return None;
        }
        Some(Self {
            id: AccountId(format!("{}{key}", crate::managed_codex::PREFIX)),
            label,
            observed,
        })
    }
    pub fn present(&self, row: &mut AccountRecord, now: u64) {
        if row.id != self.id
            || row.provider != ProviderKind::Codex
            || row.config_dir.is_some()
            || row.host_id.is_some()
            || row.pinned_host.is_some()
            || now < self.observed
            || now - self.observed >= 900
        {
            return;
        }
        let key = &self.id.0[crate::managed_codex::PREFIX.len()..];
        if Self::placeholder(key).as_deref() != Some(row.label.as_str()) {
            return;
        }
        row.label = self.label.clone();
        row.facets.insert(
            "vapor-managed-display".into(),
            serde_json::json!({"label":self.label,"observed_at_secs":self.observed}),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vapor_proto::AccountReadiness;
    #[test]
    fn only_local_matching_unchanged_generic_enrollments_receive_recent_observations() {
        let path =
            std::env::temp_dir().join(format!("vapor-local-login-{:032x}", rand::random::<u128>()));
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("auth.json"), "{}\n").unwrap();
        let row = AccountRecord {
            facets: Default::default(),
            id: AccountId("codex:default".into()),
            provider: ProviderKind::Codex,
            label: "Codex (default)".into(),
            host_id: None,
            pinned_host: None,
            config_dir: Some(path.to_string_lossy().into_owned()),
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        };
        let login = NativeCodexDisplay::capture(
            &row,
            ProfileStamp::read(&path).unwrap(),
            "example@example.test".into(),
            Some("pro".into()),
            10,
        )
        .unwrap();
        let mut displayed = row.clone();
        login.present(&mut displayed, 15);
        assert_eq!(displayed.label, "example@example.test (local)");
        assert_eq!(displayed.facets["vapor-native-login"]["plan"], "pro");
        let mut expired = row.clone();
        login.present(&mut expired, 910);
        assert_eq!(expired, row);
        let mut custom = row.clone();
        custom.label = "operator label".into();
        let expected = custom.clone();
        login.present(&mut custom, 15);
        assert_eq!(custom, expected);
        std::fs::write(path.join("auth.json"), "{\"changed\":true}\n").unwrap();
        let mut switched = row.clone();
        login.present(&mut switched, 20);
        assert_eq!(switched, row);
        std::fs::remove_dir_all(path).unwrap();
    }
}
