//! Relates the seats returned by a profile manager to local native accounts during import.
use crate::native_codex_display::{ManagedCodexDisplay, NativeCodexDisplay, ProfileStamp};
use std::collections::BTreeMap;
use vapor_core::PoolLedger;
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, ImportAccountsResponse, ImportInventoryRow,
    ImportSource, ImportStatus, ProviderKind,
};

pub use crate::managed_codex::ManagedCodexSeat as ManagedCandidate;

#[derive(Default)]
pub struct LocalAccountInventory {
    candidates: Vec<Candidate>,
    notices: Vec<ImportInventoryRow>,
    native_displays: Vec<NativeCodexDisplay>,
    managed_displays: Vec<ManagedCodexDisplay>,
    missing_managed_reason: Option<&'static str>,
    legacy_managed: Vec<(AccountId, String, Option<AccountId>)>,
}

struct Candidate {
    record: AccountRecord,
    source: ImportSource,
    identity: Option<String>,
    reason: Option<String>,
}

pub struct AppliedImport {
    pub response: ImportAccountsResponse,
    /// New accounts and provider-managed readiness transitions, for persistence and events.
    pub changed: Vec<AccountRecord>,
    pub native_displays: Vec<NativeCodexDisplay>,
    pub managed_displays: Vec<ManagedCodexDisplay>,
}

/// Read the declared local profile sources. Other machines' directories and
/// credential stores are never scanned. Import callers own the ledger mutation.
pub fn discover_local_inventory(
    home: &std::path::Path,
    existing: &[AccountRecord],
) -> LocalAccountInventory {
    use crate::{codex_rpc, managed_codex};
    use std::path::Path;
    use std::time::{Duration, Instant};
    let mut out = LocalAccountInventory::default();
    let seats = match managed_codex::inventory(home) {
        Ok(seats) => {
            out.missing_managed_reason = Some("unavailable");
            seats
        }
        Err(_) => {
            out.missing_managed_reason = Some("authority_offline");
            out.notice(ImportSource::Managed, "authority_offline");
            Vec::new()
        }
    };
    out.collect_managed_aliases(home, existing);
    let accounts = crate::import::discover_local_accounts(home);
    let compare = !seats.is_empty()
        || accounts
            .iter()
            .filter(|r| r.provider == ProviderKind::Codex)
            .count()
            > 1;
    for seat in seats {
        out.add_managed(seat);
    }
    let bin = std::env::var("VAPOR_CODEX_BIN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "codex".into());
    let deadline = Instant::now() + Duration::from_secs(5);
    let root = home.join(".config/vapor/profiles");
    for mut record in accounts {
        let path = record.config_dir.as_deref().map(Path::new);
        let managed_by_vapor = path.is_some_and(|p| p.starts_with(&root));
        let mut key = None;
        if record.provider == ProviderKind::Codex
            && let Some(path) = path
        {
            if managed_codex::owns_profile(home, path) {
                continue;
            }
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(3));
            // Native helpers consult the OS user's keychain. When inspecting another home,
            // report the candidate without attributing the current user's login to it.
            let same_user = std::env::var_os("HOME").is_some_and(|value| Path::new(&value) == home);
            let stamp = ProfileStamp::read(path);
            let login = if same_user && !remaining.is_zero() {
                codex_rpc::onboarding_login(&bin, path, compare, remaining)
            } else {
                None
            };
            if let Some(login) = login {
                key = login.identity;
                if !managed_by_vapor
                    && let Some(stamp) = stamp
                    && let Ok(time) =
                        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                    && let Some(display) = NativeCodexDisplay::capture(
                        &record,
                        stamp,
                        login.email,
                        login.plan,
                        time.as_secs(),
                    )
                {
                    out.native_displays.push(display);
                }
            } else {
                record.readiness = AccountReadiness::Limited {
                    reason: "Local login unavailable".into(),
                    resets_at_secs: None,
                };
            }
        }
        out.add_native(record, key, managed_by_vapor);
    }
    out
}

use crate::managed_codex::valid_key as digest;

const DUPLICATE_SEAT: &str = "Duplicate provider seat";

fn duplicate_readiness(state: &AccountReadiness) -> bool {
    matches!(state, AccountReadiness::Limited { reason, .. } if reason == DUPLICATE_SEAT)
}

pub fn managed_readiness(ready: bool, reason: &str) -> AccountReadiness {
    if ready {
        AccountReadiness::Ready
    } else {
        AccountReadiness::Limited {
            resets_at_secs: None,
            reason: format!("Managed profile: {reason}"),
        }
    }
}

pub fn managed_readiness_owned(state: &AccountReadiness) -> bool {
    matches!(state, AccountReadiness::Ready)
        || matches!(state,AccountReadiness::Limited{reason,..} if reason.starts_with("Managed profile: "))
}

impl LocalAccountInventory {
    pub fn notice(&mut self, source: ImportSource, reason: &str) {
        self.notices.push(ImportInventoryRow {
            provider: ProviderKind::Codex,
            account_id: None,
            source,
            status: ImportStatus::Unavailable,
            reason: Some(reason.to_owned()),
        });
    }

    pub fn collect_managed_aliases(&mut self, home: &std::path::Path, rows: &[AccountRecord]) {
        use std::path::Path;
        for row in rows.iter().filter(|r| r.provider == ProviderKind::Codex) {
            let Some(raw) = row.config_dir.as_ref() else {
                continue;
            };
            let path = Path::new(raw);
            if !crate::managed_codex::owns_profile(home, path) {
                continue;
            }
            let real = path.canonicalize().unwrap_or_else(|_| path.to_owned());
            let target = real.ancestors().find_map(|dir| {
                let key = dir.file_name()?.to_str()?;
                let parent = dir.parent()?.file_name()?.to_str()?;
                (digest(key) && matches!(parent, "codex-personal" | "codex-profiles"))
                    .then(|| AccountId(format!("codex:managed:{key}")))
            });
            self.legacy_managed
                .push((row.id.clone(), raw.clone(), target));
        }
    }

    pub fn add_native(
        &mut self,
        record: AccountRecord,
        identity: Option<String>,
        vapor_profile: bool,
    ) {
        let reason = matches!(&record.readiness, AccountReadiness::Limited{reason,..} if reason=="Local login unavailable").then(||"unavailable".to_owned());
        self.candidates.push(Candidate {
            record,
            source: if vapor_profile {
                ImportSource::VaporProfile
            } else {
                ImportSource::Local
            },
            identity: identity.filter(|s| digest(s)),
            reason,
        });
    }

    pub fn add_managed(&mut self, seat: ManagedCandidate) {
        let reason = match seat.reason.as_str() {
            "ready" if seat.ready => None,
            s @ ("qualification_expired"
            | "needs_reconciliation"
            | "busy"
            | "quota_limited"
            | "other_machine"
            | "reserve_held"
            | "unavailable") => Some(s.to_owned()),
            _ => Some("unavailable".to_owned()),
        };
        let display = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|t| ManagedCodexDisplay::new(&seat.profile_key, seat.label, t.as_secs()));
        let Some((display, placeholder)) =
            display.zip(ManagedCodexDisplay::placeholder(&seat.profile_key))
        else {
            self.notice(ImportSource::Managed, "unavailable");
            return;
        };
        self.managed_displays.push(display);
        self.candidates.push(Candidate {
            record: AccountRecord {
                facets: Default::default(),
                id: AccountId(format!("codex:managed:{}", seat.profile_key)),
                label: placeholder,
                provider: ProviderKind::Codex,
                host_id: None,
                pinned_host: None,
                config_dir: None,
                readiness: managed_readiness(
                    reason.is_none(),
                    reason.as_deref().unwrap_or("ready"),
                ),
                usage: None,
                active_sessions: 0,
                active_frontier_sessions: 0,
                supports_images: true,
            },
            source: ImportSource::Managed,
            identity: seat.identity.filter(|s| digest(s)),
            reason,
        });
    }

    pub fn apply(self, ledger: &mut PoolLedger) -> AppliedImport {
        self.apply_for_host(ledger, None)
    }

    pub fn apply_for_host(
        mut self,
        ledger: &mut PoolLedger,
        host: Option<&vapor_proto::HostId>,
    ) -> AppliedImport {
        let local = |row: &AccountRecord| {
            row.host_id.as_ref().is_none_or(|h| Some(h) == host)
                && row.pinned_host.as_ref().is_none_or(|h| Some(h) == host)
        };
        // Prefer the login already used by leases. For new aliases prefer a ready seat.
        self.candidates.sort_by_key(|c| {
            let prior = existing(ledger, &c.record).and_then(|id| ledger.get_account(&id));
            (
                prior.is_none(),
                prior.is_some_and(|p| duplicate_readiness(&p.readiness)),
                c.reason.is_some(),
                c.source != ImportSource::Managed,
            )
        });
        let mut identities = BTreeMap::<String, AccountId>::new();
        let mut imported = Vec::new();
        let mut skipped = Vec::new();
        let mut changed = Vec::new();
        if let Some(reason) = self.missing_managed_reason {
            let declared: std::collections::BTreeSet<_> = self
                .candidates
                .iter()
                .filter(|c| c.source == ImportSource::Managed)
                .map(|c| &c.record.id)
                .collect();
            let absent: Vec<_> = ledger
                .accounts()
                .filter(|r| {
                    local(r)
                        && r.provider == ProviderKind::Codex
                        && r.config_dir.is_none()
                        && r.id
                            .0
                            .strip_prefix(crate::managed_codex::PREFIX)
                            .is_some_and(digest)
                        && !declared.contains(&r.id)
                })
                .map(|r| (r.id.clone(), r.readiness.clone()))
                .collect();
            for (id, prior) in absent {
                let next = managed_readiness(false, reason);
                if managed_readiness_owned(&prior)
                    && prior != next
                    && let Some(updated) = ledger.set_account_readiness(&id, next)
                {
                    changed.push(updated);
                }
                self.notices.push(ImportInventoryRow {
                    provider: ProviderKind::Codex,
                    source: ImportSource::Managed,
                    status: ImportStatus::Unavailable,
                    account_id: Some(id),
                    reason: Some(reason.into()),
                });
            }
        }
        for (id, path, target) in self.legacy_managed {
            let Some(prior) = ledger.get_account(&id) else {
                continue;
            };
            if !local(prior)
                || prior.provider != ProviderKind::Codex
                || prior.config_dir.as_deref() != Some(path.as_str())
            {
                continue;
            }
            let limited = managed_readiness(false, "duplicate");
            if !matches!(
                prior.readiness,
                AccountReadiness::Held { .. } | AccountReadiness::SignedOut
            ) && prior.readiness != limited
                && let Some(updated) = ledger.set_account_readiness(&id, limited)
            {
                changed.push(updated);
            }
            self.notices.push(ImportInventoryRow {
                provider: ProviderKind::Codex,
                source: ImportSource::Managed,
                status: ImportStatus::Alias,
                account_id: target.or(Some(id)),
                reason: Some("duplicate".into()),
            });
        }
        for candidate in self.candidates {
            let Candidate {
                record,
                source,
                identity,
                reason,
            } = candidate;
            let provider = record.provider;
            let known = existing(ledger, &record);
            let mut id = known.clone().unwrap_or_else(|| record.id.clone());
            if let Some(ref known_id) = known
                && let Some(prior) = ledger.get_account(known_id)
                && (!local(prior)
                    || prior.provider != provider
                    || (source == ImportSource::Managed && prior.config_dir.is_some())
                    || (provider == ProviderKind::Codex
                        && prior.config_dir.as_deref().map(clean_path)
                            != record.config_dir.as_deref().map(clean_path)))
            {
                skipped.push(record.id);
                self.notices.push(ImportInventoryRow {
                    provider,
                    source,
                    status: ImportStatus::Unavailable,
                    account_id: None,
                    reason: Some("conflict".into()),
                });
                continue;
            }
            let alias = identity
                .as_ref()
                .and_then(|i| identities.get(i))
                .filter(|other| **other != id);
            let (status, reason) = if let Some(other) = alias {
                skipped.push(record.id.clone());
                if known.is_some()
                    && let Some(prior) = ledger.get_account(&id)
                    && !matches!(
                        prior.readiness,
                        AccountReadiness::SignedOut | AccountReadiness::Held { .. }
                    )
                    && !duplicate_readiness(&prior.readiness)
                    && let Some(updated) = ledger.set_account_readiness(
                        &id,
                        AccountReadiness::Limited {
                            reason: DUPLICATE_SEAT.to_owned(),
                            resets_at_secs: None,
                        },
                    )
                {
                    changed.push(updated);
                }
                id = other.clone();
                (ImportStatus::Alias, Some("duplicate".into()))
            } else {
                let was_known = known.is_some();
                if was_known {
                    skipped.push(record.id.clone());
                    if let Some(prior) = ledger.get_account(&id)
                        && prior.provider == ProviderKind::Codex
                        && record.provider == ProviderKind::Codex
                    {
                        let mut next = prior.clone();
                        // A formerly duplicated seat may return to routing only after a
                        // new positive seat comparison. A failed native lookup is insufficient.
                        let recovered = identity.is_some() && duplicate_readiness(&prior.readiness);
                        if source == ImportSource::Managed
                            && prior.config_dir.is_none()
                            && (recovered || managed_readiness_owned(&prior.readiness))
                        {
                            next.readiness = record.readiness.clone();
                        }
                        if source != ImportSource::Managed
                            && prior.config_dir == record.config_dir
                            && (recovered
                                || prior.readiness == AccountReadiness::Ready
                                || matches!(&prior.readiness,AccountReadiness::Limited{reason,..} if reason=="Local login unavailable"))
                        {
                            next.readiness = record.readiness.clone();
                        }
                        // The caller holds the ledger write lock; no lease or concurrent meter is lost.
                        if &next != prior {
                            ledger.upsert_account(next.clone());
                            changed.push(next);
                        }
                    }
                } else {
                    let (added, skips) = ledger.import_accounts(vec![record]);
                    changed.extend(added.iter().cloned());
                    imported.extend(added);
                    skipped.extend(skips);
                }
                if let Some(i) = identity {
                    identities.insert(i, id.clone());
                }
                (
                    if reason.is_some() {
                        ImportStatus::Unavailable
                    } else if was_known {
                        ImportStatus::Existing
                    } else {
                        ImportStatus::Imported
                    },
                    reason,
                )
            };
            self.notices.push(ImportInventoryRow {
                provider,
                account_id: Some(id),
                source,
                status,
                reason,
            });
        }
        AppliedImport {
            response: ImportAccountsResponse {
                imported,
                skipped,
                inventory: self.notices,
            },
            changed,
            native_displays: self.native_displays,
            managed_displays: self.managed_displays,
        }
    }
}

fn clean_path(raw: &str) -> &str {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() && !raw.trim().is_empty() {
        "/"
    } else {
        trimmed
    }
}

fn existing(ledger: &PoolLedger, record: &AccountRecord) -> Option<AccountId> {
    ledger
        .get_account(&record.id)
        .map(|a| a.id.clone())
        .or_else(|| {
            let path = record.config_dir.as_deref()?;
            ledger
                .accounts()
                .find(|a| {
                    a.config_dir
                        .as_deref()
                        .is_some_and(|d| clean_path(d) == clean_path(path))
                })
                .map(|a| a.id.clone())
        })
}
