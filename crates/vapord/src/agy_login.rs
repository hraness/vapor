//! The native status line identifies the Google account behind this host's shared login.

use serde::{Deserialize, Serialize};
use std::{path::Path, process::Stdio};
use tokio::process::Command;
use vapor_proto::{AccountRecord, HostId, ProviderKind};

const MAX_AGE_SECS: u64 = 900;
const FACET: &str = "vapor-native-login";

#[derive(Deserialize, Serialize)]
pub(crate) struct NativeLogin {
    email: String,
    plan: Option<String>,
}

/// A scan can invalidate an observation while the preceding native probe is finishing.
#[derive(Default)]
pub(crate) struct LoginCache {
    pub generation: u64,
    pub reading: Option<CachedLogin>,
}

impl LoginCache {
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.reading = None;
    }
}
pub(crate) struct CachedLogin {
    observed_at: u64,
    directory: Option<String>,
    host: Option<HostId>,
    pin: Option<HostId>,
    login: Option<NativeLogin>,
}

impl CachedLogin {
    pub fn new(row: &AccountRecord, login: Option<NativeLogin>) -> Self {
        Self {
            observed_at: crate::DaemonState::now_secs(),
            directory: row.config_dir.clone(),
            host: row.host_id.clone(),
            pin: row.pinned_host.clone(),
            login,
        }
    }

    pub fn current(&self, row: &AccountRecord) -> bool {
        let ttl = if self.login.is_some() {
            MAX_AGE_SECS
        } else {
            60
        };
        row.provider == ProviderKind::Antigravity
            && row.id.0 == "antigravity:local"
            && row.config_dir == self.directory
            && row.host_id == self.host
            && row.pinned_host == self.pin
            && crate::DaemonState::now_secs().saturating_sub(self.observed_at) < ttl
    }

    pub fn present(&self, row: &mut AccountRecord) {
        if let Some(login) = &self.login
            && self.current(row)
        {
            if row.label == "Antigravity (local)" {
                row.label = format!("{} (local)", login.email);
            }
            row.facets.insert(
                FACET.into(),
                serde_json::json!({
                    "email": login.email, "plan": login.plan, "observed_at_secs": self.observed_at,
                }),
            );
        }
    }
}

pub(crate) fn native_index(rows: &[AccountRecord], host: &HostId) -> Option<usize> {
    let mut local = rows.iter().enumerate().filter(|(_, row)| {
        row.provider == ProviderKind::Antigravity && crate::trail::local_enrollment(row, host)
    });
    let (index, row) = local.next()?;
    (local.next().is_none() && row.id.0 == "antigravity:local").then_some(index)
}

pub(crate) async fn observe(binary: &str, home: &Path) -> Option<NativeLogin> {
    // The helper owns and reaps its isolated PTY process, including on its internal deadline.
    let output = Command::new("python3")
        .args(["-I", "-c", include_str!("agy_login.py"), binary])
        .env("HOME", home)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() || output.stdout.len() > 2048 {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vapor_proto::{AccountId, AccountReadiness, HostId};

    fn native() -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId("antigravity:local".into()),
            label: "Antigravity (local)".into(),
            provider: ProviderKind::Antigravity,
            host_id: None,
            pinned_host: Some(HostId("local".into())),
            config_dir: Some("/example/native".into()),
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: false,
        }
    }

    #[test]
    fn native_name_refines_only_the_matching_generic_enrollment() {
        let row = native();
        let observation = CachedLogin::new(
            &row,
            Some(NativeLogin {
                email: "builder@example.org".into(),
                plan: Some("Google AI Ultra".into()),
            }),
        );
        let mut shown = row.clone();
        observation.present(&mut shown);
        assert_eq!(shown.label, "builder@example.org (local)");
        assert_eq!(
            shown.facets["vapor-native-login"]["plan"],
            "Google AI Ultra"
        );
        shown.label = "Studio".into();
        observation.present(&mut shown);
        assert_eq!(shown.label, "Studio");
        let mut moved = row;
        moved.config_dir = Some("/another/native".into());
        observation.present(&mut moved);
        assert!(!moved.facets.contains_key("vapor-native-login"));
    }
}
