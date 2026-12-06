//! Pure in-memory `PoolLedger` managing accounts and monotonic-token leases.

use std::collections::{BTreeMap, BTreeSet};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, Lease, LeaseToken, ModelTier,
    PoolSnapshot, UsageSnapshot,
};

use crate::contracts::RoutingPolicy;
use crate::ranking::{
    can_use_frontier, is_account_eligible, rank_accounts, select_cross_provider_tier,
};

/// Error returned when removing an account from [`PoolLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoveAccountError {
    /// No account with the requested ID exists in the ledger.
    NotFound,
    /// Account still holds active sessions and `force` was `false`.
    ActiveSessions(u32),
}

/// Pure in-memory ledger of pooled accounts and active leases with monotonic `LeaseToken` fencing.
#[derive(Debug, Clone)]
pub struct PoolLedger {
    accounts: BTreeMap<AccountId, AccountRecord>,
    leases: BTreeMap<LeaseToken, Lease>,
    next_token: u64,
}

impl Default for PoolLedger {
    fn default() -> Self {
        Self::new()
    }
}

impl PoolLedger {
    /// Creates an empty ledger whose first issued token will be `LeaseToken(1)`.
    pub fn new() -> Self {
        Self {
            accounts: BTreeMap::new(),
            leases: BTreeMap::new(),
            next_token: 1,
        }
    }

    /// Inserts or updates an account record while preserving exact live lease counts.
    pub fn upsert_account(&mut self, mut account: AccountRecord) {
        let (active, frontier) = self.count_leases_for_account(&account.id);
        account.active_sessions = active;
        account.active_frontier_sessions = frontier;
        self.accounts.insert(account.id.clone(), account);
    }

    /// Restores unexpired leases (e.g. from persisted `pool.json`), advances `next_token`
    /// past all restored fencing tokens, and recomputes account active session counts.
    pub fn restore_leases(&mut self, leases: Vec<Lease>, now_secs: u64) {
        for lease in leases {
            // Even expired/removed records fence every token previously observed.
            self.next_token = self.next_token.max(lease.token.0.saturating_add(1));
            if lease.expires_at_secs <= now_secs {
                continue;
            }
            if lease.token.0 == 0
                || lease.token.0 == u64::MAX
                || !self
                    .accounts
                    .get(&lease.account_id)
                    .is_some_and(|account| account.provider == lease.provider)
            {
                continue;
            }
            self.leases.entry(lease.token).or_insert(lease);
        }

        let account_ids: Vec<AccountId> = self.accounts.keys().cloned().collect();
        for id in account_ids {
            let (active, frontier) = self.count_leases_for_account(&id);
            if let Some(acc) = self.accounts.get_mut(&id) {
                acc.active_sessions = active;
                acc.active_frontier_sessions = frontier;
            }
        }
    }

    /// Restores the durable fencing watermark even when no active leases remain.
    pub fn restore_token_watermark(&mut self, watermark: u64) {
        self.next_token = self.next_token.max(watermark.saturating_add(1));
    }

    /// Insert-only import of discovered accounts.
    ///
    /// Skips any account whose `id` OR normalized `config_dir` is already present in the ledger,
    /// ensuring existing `usage`, `label`, and `Held`/`Limited` state are never clobbered.
    pub fn import_accounts(
        &mut self,
        discovered: Vec<AccountRecord>,
    ) -> (Vec<AccountRecord>, Vec<AccountId>) {
        let mut existing_dirs: BTreeSet<String> = self
            .accounts
            .values()
            .filter_map(|acc| acc.config_dir.as_deref().map(normalize_config_dir))
            .collect();

        let mut imported = Vec::new();
        let mut skipped = Vec::new();

        for acc in discovered {
            let norm_dir = acc.config_dir.as_deref().map(normalize_config_dir);
            let dir_exists = norm_dir
                .as_ref()
                .is_some_and(|dir| existing_dirs.contains(dir));
            if self.accounts.contains_key(&acc.id) || dir_exists {
                skipped.push(acc.id);
                continue;
            }
            if let Some(dir) = norm_dir {
                existing_dirs.insert(dir);
            }
            let id = acc.id.clone();
            self.upsert_account(acc);
            if let Some(stored) = self.accounts.get(&id).cloned() {
                imported.push(stored);
            }
        }

        (imported, skipped)
    }

    /// Updates ONLY `account.readiness` for an existing account without touching `usage`,
    /// `label`, or active lease counts.
    pub fn set_account_readiness(
        &mut self,
        id: &AccountId,
        readiness: AccountReadiness,
    ) -> Option<AccountRecord> {
        let acc = self.accounts.get_mut(id)?;
        acc.readiness = readiness;
        Some(acc.clone())
    }

    /// Updates ONLY `account.usage` for an existing account without clobbering `readiness`,
    /// `label`, or resurrecting a removed account.
    pub fn update_account_usage(
        &mut self,
        id: &AccountId,
        usage: UsageSnapshot,
    ) -> Option<AccountRecord> {
        let acc = self.accounts.get_mut(id)?;
        acc.usage = Some(usage);
        Some(acc.clone())
    }

    /// Removes an account from the ledger.
    ///
    /// - Returns `Err(RemoveAccountError::NotFound)` if `id` does not exist.
    /// - Returns `Err(RemoveAccountError::ActiveSessions(n))` if `active_sessions > 0` and `!force`.
    /// - Otherwise revokes any active leases for `id`, removes the account, and returns the
    ///   revoked leases.
    pub fn remove_account(
        &mut self,
        id: &AccountId,
        force: bool,
    ) -> Result<Vec<Lease>, RemoveAccountError> {
        if !self.accounts.contains_key(id) {
            return Err(RemoveAccountError::NotFound);
        }
        let (active, _) = self.count_leases_for_account(id);
        if active > 0 && !force {
            return Err(RemoveAccountError::ActiveSessions(active));
        }

        let tokens_to_revoke: Vec<LeaseToken> = self
            .leases
            .iter()
            .filter_map(|(&token, lease)| (&lease.account_id == id).then_some(token))
            .collect();
        let mut revoked = Vec::with_capacity(tokens_to_revoke.len());
        for token in tokens_to_revoke {
            if let Some(lease) = self.release(token) {
                revoked.push(lease);
            }
        }
        self.accounts.remove(id);
        Ok(revoked)
    }

    /// Returns a reference to an account by ID.
    pub fn get_account(&self, id: &AccountId) -> Option<&AccountRecord> {
        self.accounts.get(id)
    }

    /// Returns a reference to a live lease by fencing token.
    pub fn get_lease(&self, token: LeaseToken) -> Option<&Lease> {
        self.leases.get(&token)
    }

    /// Returns an iterator over all enrolled accounts in deterministic `AccountId` order.
    pub fn accounts(&self) -> impl Iterator<Item = &AccountRecord> {
        self.accounts.values()
    }

    /// Returns an iterator over all live leases in deterministic `LeaseToken` order.
    pub fn leases(&self) -> impl Iterator<Item = &Lease> {
        self.leases.values()
    }

    /// Acquires a lease for the best-ranked eligible account matching `req` and `policy`.
    pub fn acquire(
        &mut self,
        req: &AcquireLeaseRequest,
        now_secs: u64,
        policy: &RoutingPolicy,
    ) -> Option<Lease> {
        self.acquire_with_preferred(req, now_secs, policy, None)
    }

    /// Prioritizes a plugin suggestion within the existing provider/tier passes.
    /// Eligibility, host pins, exclusions, image support and frontier limits still apply.
    pub fn acquire_with_preferred(
        &mut self,
        req: &AcquireLeaseRequest,
        now_secs: u64,
        policy: &RoutingPolicy,
        preferred_account: Option<&AccountId>,
    ) -> Option<Lease> {
        let effective_policy = RoutingPolicy {
            allow_model_fallback: policy.allow_model_fallback && req.allow_model_fallback,
            allow_cross_provider: policy.allow_cross_provider && req.allow_cross_provider,
            frontier_sessions_per_account: policy.frontier_sessions_per_account,
            preferred_host: policy.preferred_host.clone(),
        };

        let all_accounts: Vec<AccountRecord> = self.accounts.values().cloned().collect();
        let mut ranked = rank_accounts(&all_accounts, now_secs);
        // Stable preference among otherwise eligible candidates. Keep the existing
        // provider/tier fallback ordering and the same admission checks below.
        if let Some(preferred) = preferred_account {
            ranked.sort_by_key(|account| account.id != *preferred);
        }

        // 1) Same provider, requested tier.
        let selected = ranked
            .iter()
            .copied()
            .find(|acc| {
                acc.provider == req.provider
                    && is_account_eligible(
                        acc,
                        &req.host_id,
                        &req.exclude_accounts,
                        req.has_queued_images,
                    )
                    && (req.tier != ModelTier::Frontier || can_use_frontier(acc, &effective_policy))
            })
            .map(|acc| (acc.id.clone(), acc.provider, req.tier))
            // 2) Same provider model fallback (Frontier -> Standard).
            .or_else(|| {
                if effective_policy.allow_model_fallback && req.tier == ModelTier::Frontier {
                    ranked
                        .iter()
                        .copied()
                        .find(|acc| {
                            acc.provider == req.provider
                                && is_account_eligible(
                                    acc,
                                    &req.host_id,
                                    &req.exclude_accounts,
                                    req.has_queued_images,
                                )
                        })
                        .map(|acc| (acc.id.clone(), acc.provider, ModelTier::Standard))
                } else {
                    None
                }
            })
            // 3) Cross-provider fallback.
            .or_else(|| {
                if effective_policy.allow_cross_provider {
                    ranked
                        .iter()
                        .copied()
                        .find(|acc| {
                            acc.provider != req.provider
                                && is_account_eligible(
                                    acc,
                                    &req.host_id,
                                    &req.exclude_accounts,
                                    req.has_queued_images,
                                )
                        })
                        .map(|acc| {
                            let tier = select_cross_provider_tier(acc, req.tier, &effective_policy);
                            (acc.id.clone(), acc.provider, tier)
                        })
                } else {
                    None
                }
            });

        let (account_id, provider, tier) = selected?;

        let token = LeaseToken(self.next_token);
        self.next_token = self.next_token.checked_add(1)?;

        let lease = Lease {
            token,
            session_id: req.session_id.clone(),
            host_id: req.host_id.clone(),
            account_id: account_id.clone(),
            provider,
            tier,
            acquired_at_secs: now_secs,
            expires_at_secs: now_secs.saturating_add(req.ttl_secs),
        };

        self.leases.insert(token, lease.clone());
        if let Some(acc) = self.accounts.get_mut(&account_id) {
            acc.active_sessions = acc.active_sessions.saturating_add(1);
            if tier == ModelTier::Frontier {
                acc.active_frontier_sessions = acc.active_frontier_sessions.saturating_add(1);
            }
        }

        Some(lease)
    }

    /// Renews a live, non-expired lease until `now_secs + ttl_secs`.
    ///
    /// Returns `false` if the token is unknown or already expired (`expires_at_secs <= now_secs`).
    pub fn renew(&mut self, token: LeaseToken, now_secs: u64, ttl_secs: u64) -> bool {
        let Some(lease) = self.leases.get_mut(&token) else {
            return false;
        };
        if lease.expires_at_secs <= now_secs {
            return false;
        }
        lease.expires_at_secs = now_secs.saturating_add(ttl_secs);
        true
    }

    /// Releases a live lease by fencing token, decrementing the account's active counts.
    pub fn release(&mut self, token: LeaseToken) -> Option<Lease> {
        let lease = self.leases.remove(&token)?;
        if let Some(acc) = self.accounts.get_mut(&lease.account_id) {
            acc.active_sessions = acc.active_sessions.saturating_sub(1);
            if lease.tier == ModelTier::Frontier {
                acc.active_frontier_sessions = acc.active_frontier_sessions.saturating_sub(1);
            }
        }
        Some(lease)
    }

    /// Expires and removes all leases with `expires_at_secs <= now_secs`.
    pub fn expire_stale(&mut self, now_secs: u64) -> Vec<Lease> {
        let stale_tokens: Vec<LeaseToken> = self
            .leases
            .iter()
            .filter_map(|(&token, lease)| (lease.expires_at_secs <= now_secs).then_some(token))
            .collect();

        let mut expired = Vec::with_capacity(stale_tokens.len());
        for token in stale_tokens {
            if let Some(lease) = self.release(token) {
                expired.push(lease);
            }
        }
        expired
    }

    /// Captures a deterministic `PoolSnapshot` at `now_secs`.
    pub fn snapshot(&self, now_secs: u64) -> PoolSnapshot {
        PoolSnapshot {
            generated_at_secs: now_secs,
            accounts: self.accounts.values().cloned().collect(),
            leases: self.leases.values().cloned().collect(),
            metadata: BTreeMap::from([(
                "lease_token_watermark".to_string(),
                self.next_token.saturating_sub(1).to_string(),
            )]),
        }
    }

    /// Checks all ledger accounting and fencing invariants.
    pub fn verify_invariants(&self) -> Result<(), String> {
        let mut seen_pairs = BTreeSet::new();
        for (&token, lease) in &self.leases {
            if lease.token != token {
                return Err(format!(
                    "map key {:?} disagrees with lease.token {:?}",
                    token, lease.token
                ));
            }
            if token.0 >= self.next_token {
                return Err(format!(
                    "live token {} >= next_token {}",
                    token.0, self.next_token
                ));
            }
            if !seen_pairs.insert((lease.session_id.clone(), token)) {
                return Err(format!(
                    "duplicate active lease for ({:?}, {:?})",
                    lease.session_id, token
                ));
            }
        }

        for (id, acc) in &self.accounts {
            let (active, frontier) = self.count_leases_for_account(id);
            if acc.active_sessions != active {
                return Err(format!(
                    "account {} active_sessions={} != live leases {}",
                    id.0, acc.active_sessions, active
                ));
            }
            if acc.active_frontier_sessions != frontier {
                return Err(format!(
                    "account {} active_frontier_sessions={} != live frontier leases {}",
                    id.0, acc.active_frontier_sessions, frontier
                ));
            }
            if acc.active_frontier_sessions > acc.active_sessions {
                return Err(format!(
                    "account {} active_frontier_sessions={} > active_sessions={}",
                    id.0, acc.active_frontier_sessions, acc.active_sessions
                ));
            }
        }

        Ok(())
    }

    fn count_leases_for_account(&self, account_id: &AccountId) -> (u32, u32) {
        let mut active = 0u32;
        let mut frontier = 0u32;
        for lease in self.leases.values() {
            if &lease.account_id == account_id {
                active = active.saturating_add(1);
                if lease.tier == ModelTier::Frontier {
                    frontier = frontier.saturating_add(1);
                }
            }
        }
        (active, frontier)
    }
}

fn normalize_config_dir(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() && !raw.trim().is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use vapor_proto::{AccountReadiness, HostId, ProviderKind, SessionId};

    fn make_account(id: &str, provider: ProviderKind) -> AccountRecord {
        AccountRecord {
            facets: Default::default(),
            id: AccountId(id.to_string()),
            label: id.to_string(),
            provider,
            host_id: None,
            pinned_host: None,
            config_dir: None,
            readiness: AccountReadiness::Ready,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        }
    }

    fn make_req(session: &str, provider: ProviderKind, tier: ModelTier) -> AcquireLeaseRequest {
        AcquireLeaseRequest {
            session_id: SessionId(session.to_string()),
            host_id: HostId("host-1".to_string()),
            provider,
            tier,
            exclude_accounts: vec![],
            allow_model_fallback: true,
            allow_cross_provider: true,
            has_queued_images: false,
            ttl_secs: 60,
        }
    }

    #[test]
    fn acquire_renew_release_expire_lifecycle() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("c1", ProviderKind::Claude));
        let policy = RoutingPolicy::default();

        let lease1 = ledger
            .acquire(
                &make_req("s1", ProviderKind::Claude, ModelTier::Frontier),
                100,
                &policy,
            )
            .expect("should acquire lease1");
        assert_eq!(lease1.token, LeaseToken(1));
        assert_eq!(lease1.expires_at_secs, 160);
        assert_eq!(
            ledger
                .get_account(&AccountId("c1".into()))
                .unwrap()
                .active_sessions,
            1
        );
        assert_eq!(
            ledger
                .get_account(&AccountId("c1".into()))
                .unwrap()
                .active_frontier_sessions,
            1
        );

        // Renew before expiry succeeds.
        assert!(ledger.renew(lease1.token, 130, 60));
        assert_eq!(ledger.get_lease(lease1.token).unwrap().expires_at_secs, 190);

        // Renew at or after expiry fails.
        assert!(!ledger.renew(lease1.token, 190, 60));

        // Upsert account preserves live lease counts.
        let mut updated = make_account("c1", ProviderKind::Claude);
        updated.active_sessions = 999;
        updated.active_frontier_sessions = 999;
        ledger.upsert_account(updated);
        assert_eq!(
            ledger
                .get_account(&AccountId("c1".into()))
                .unwrap()
                .active_sessions,
            1
        );
        assert_eq!(
            ledger
                .get_account(&AccountId("c1".into()))
                .unwrap()
                .active_frontier_sessions,
            1
        );

        // Expire stale at 190 removes lease1 and zeroes counts.
        let expired = ledger.expire_stale(190);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].token, LeaseToken(1));
        assert_eq!(
            ledger
                .get_account(&AccountId("c1".into()))
                .unwrap()
                .active_sessions,
            0
        );
        assert_eq!(
            ledger
                .get_account(&AccountId("c1".into()))
                .unwrap()
                .active_frontier_sessions,
            0
        );

        // Double release is safe and does not underflow.
        assert!(ledger.release(lease1.token).is_none());
        ledger.verify_invariants().unwrap();
    }

    #[test]
    fn snapshot_reflects_current_state() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("c1", ProviderKind::Claude));
        let policy = RoutingPolicy::default();
        let lease = ledger
            .acquire(
                &make_req("s1", ProviderKind::Claude, ModelTier::Standard),
                50,
                &policy,
            )
            .unwrap();
        let snap = ledger.snapshot(55);
        assert_eq!(snap.generated_at_secs, 55);
        assert_eq!(snap.accounts.len(), 1);
        assert_eq!(snap.leases, vec![lease]);
    }

    #[test]
    fn acquire_enforces_frontier_cap_and_falls_back_to_standard_and_cross_provider() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("c1", ProviderKind::Claude));
        ledger.upsert_account(make_account("agy1", ProviderKind::Antigravity));

        let policy = RoutingPolicy {
            allow_model_fallback: true,
            allow_cross_provider: true,
            frontier_sessions_per_account: 1,
            preferred_host: None,
        };

        // First frontier lease takes c1 at Frontier.
        let l1 = ledger
            .acquire(
                &make_req("s1", ProviderKind::Claude, ModelTier::Frontier),
                100,
                &policy,
            )
            .unwrap();
        assert_eq!(l1.account_id, AccountId("c1".into()));
        assert_eq!(l1.tier, ModelTier::Frontier);

        // Second frontier lease hits cap=1 on c1, falls back to Standard on c1.
        let l2 = ledger
            .acquire(
                &make_req("s2", ProviderKind::Claude, ModelTier::Frontier),
                100,
                &policy,
            )
            .unwrap();
        assert_eq!(l2.account_id, AccountId("c1".into()));
        assert_eq!(l2.tier, ModelTier::Standard);

        // Excluding c1 falls back cross-provider to agy1 at Frontier.
        let mut req3 = make_req("s3", ProviderKind::Claude, ModelTier::Frontier);
        req3.exclude_accounts = vec![AccountId("c1".into())];
        let l3 = ledger.acquire(&req3, 100, &policy).unwrap();
        assert_eq!(l3.account_id, AccountId("agy1".into()));
        assert_eq!(l3.provider, ProviderKind::Antigravity);
        assert_eq!(l3.tier, ModelTier::Frontier);

        // Another cross-provider request when agy1 is at frontier cap falls back to Hydrogen.
        let l4 = ledger.acquire(&req3, 100, &policy).unwrap();
        assert_eq!(l4.account_id, AccountId("agy1".into()));
        assert_eq!(l4.tier, ModelTier::Hydrogen);

        ledger.verify_invariants().unwrap();
    }

    #[test]
    fn import_accounts_is_insert_only_by_id_and_config_dir() {
        let mut ledger = PoolLedger::new();
        let mut existing = make_account("claude:work", ProviderKind::Claude);
        existing.label = "Custom Label".to_string();
        existing.config_dir = Some("/home/dev/.claude".to_string());
        existing.readiness = AccountReadiness::Held {
            reason: "maintenance".to_string(),
        };
        existing.usage = Some(UsageSnapshot {
            observed_at_secs: 500,
            five_hour: None,
            weekly: None,
            groups: vec![],
            earned_reset_available: false,
        });
        ledger.upsert_account(existing.clone());

        let mut dup_by_id = make_account("claude:work", ProviderKind::Claude);
        dup_by_id.config_dir = Some("/home/dev/other-dir".to_string());

        let mut dup_by_dir = make_account("claude:default", ProviderKind::Claude);
        dup_by_dir.config_dir = Some("/home/dev/.claude/".to_string());

        let mut fresh = make_account("codex:default", ProviderKind::Codex);
        fresh.config_dir = Some("/home/dev/.codex".to_string());

        let (imported, skipped) =
            ledger.import_accounts(vec![dup_by_id, dup_by_dir, fresh.clone()]);
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].id, fresh.id);
        assert_eq!(
            skipped,
            vec![
                AccountId("claude:work".into()),
                AccountId("claude:default".into()),
            ]
        );

        // Existing account must remain untouched.
        let stored = ledger
            .get_account(&AccountId("claude:work".into()))
            .unwrap();
        assert_eq!(stored, &existing);
        ledger.verify_invariants().unwrap();
    }

    #[test]
    fn hold_unhold_and_usage_update_do_not_clobber_each_other() {
        let mut ledger = PoolLedger::new();
        let mut acc = make_account("claude:a", ProviderKind::Claude);
        acc.usage = Some(UsageSnapshot {
            observed_at_secs: 100,
            five_hour: None,
            weekly: None,
            groups: vec![],
            earned_reset_available: false,
        });
        ledger.upsert_account(acc);

        let held = ledger
            .set_account_readiness(
                &AccountId("claude:a".into()),
                AccountReadiness::Held {
                    reason: "operator pause".to_string(),
                },
            )
            .unwrap();
        assert_eq!(
            held.readiness,
            AccountReadiness::Held {
                reason: "operator pause".to_string()
            }
        );
        assert_eq!(held.usage.as_ref().unwrap().observed_at_secs, 100);

        // Background probe usage update preserves Held readiness.
        let probed = ledger
            .update_account_usage(
                &AccountId("claude:a".into()),
                UsageSnapshot {
                    observed_at_secs: 200,
                    five_hour: None,
                    weekly: None,
                    groups: vec![],
                    earned_reset_available: true,
                },
            )
            .unwrap();
        assert_eq!(
            probed.readiness,
            AccountReadiness::Held {
                reason: "operator pause".to_string()
            }
        );
        assert_eq!(probed.usage.as_ref().unwrap().observed_at_secs, 200);

        let unheld = ledger
            .set_account_readiness(&AccountId("claude:a".into()), AccountReadiness::Ready)
            .unwrap();
        assert_eq!(unheld.readiness, AccountReadiness::Ready);
        assert_eq!(unheld.usage.as_ref().unwrap().observed_at_secs, 200);
        assert!(
            ledger
                .set_account_readiness(&AccountId("missing".into()), AccountReadiness::Ready)
                .is_none()
        );
    }

    #[test]
    fn remove_account_respects_active_sessions_and_force_flag() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("claude:a", ProviderKind::Claude));
        let policy = RoutingPolicy::default();

        assert_eq!(
            ledger.remove_account(&AccountId("missing".into()), false),
            Err(RemoveAccountError::NotFound)
        );

        let lease = ledger
            .acquire(
                &make_req("s1", ProviderKind::Claude, ModelTier::Frontier),
                100,
                &policy,
            )
            .unwrap();

        assert_eq!(
            ledger.remove_account(&AccountId("claude:a".into()), false),
            Err(RemoveAccountError::ActiveSessions(1))
        );
        assert!(ledger.get_account(&AccountId("claude:a".into())).is_some());

        let revoked = ledger
            .remove_account(&AccountId("claude:a".into()), true)
            .unwrap();
        assert_eq!(revoked, vec![lease]);
        assert!(ledger.get_account(&AccountId("claude:a".into())).is_none());
        assert!(ledger.leases().next().is_none());
        ledger.verify_invariants().unwrap();
    }

    #[test]
    fn preferred_account_does_not_override_provider_tier_or_frontier_capacity() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("a", ProviderKind::Claude));
        ledger.upsert_account(make_account("b", ProviderKind::Claude));
        ledger.upsert_account(make_account("other", ProviderKind::Codex));
        let policy = RoutingPolicy {
            frontier_sessions_per_account: 1,
            ..RoutingPolicy::default()
        };
        let first = ledger
            .acquire_with_preferred(
                &make_req("one", ProviderKind::Claude, ModelTier::Frontier),
                100,
                &policy,
                Some(&AccountId("b".into())),
            )
            .unwrap();
        assert_eq!(first.account_id.0, "b");
        let second = ledger
            .acquire_with_preferred(
                &make_req("two", ProviderKind::Claude, ModelTier::Frontier),
                100,
                &policy,
                Some(&AccountId("b".into())),
            )
            .unwrap();
        assert_eq!(second.account_id.0, "a");
        assert_eq!(second.tier, ModelTier::Frontier);
        let third = ledger
            .acquire_with_preferred(
                &make_req("three", ProviderKind::Claude, ModelTier::Standard),
                100,
                &policy,
                Some(&AccountId("other".into())),
            )
            .unwrap();
        assert_eq!(third.provider, ProviderKind::Claude);
        ledger.verify_invariants().unwrap();
    }

    proptest! {
        #[test]
        fn preferred_account_cannot_bypass_eligibility(
            held in any::<bool>(), pinned_elsewhere in any::<bool>(),
            excluded in any::<bool>(), lacks_images in any::<bool>(),
        ) {
            let mut ledger = PoolLedger::new();
            ledger.upsert_account(make_account("fallback", ProviderKind::Claude));
            let mut preferred = make_account("preferred", ProviderKind::Claude);
            if held { preferred.readiness = AccountReadiness::Held { reason: "test".into() }; }
            if pinned_elsewhere { preferred.pinned_host = Some(HostId("another-host".into())); }
            preferred.supports_images = !lacks_images;
            ledger.upsert_account(preferred);
            let mut req = make_req("session", ProviderKind::Claude, ModelTier::Standard);
            req.has_queued_images = true;
            if excluded { req.exclude_accounts.push(AccountId("preferred".into())); }
            let lease = ledger.acquire_with_preferred(
                &req, 100, &RoutingPolicy::default(), Some(&AccountId("preferred".into())),
            ).unwrap();
            let expected = if held || pinned_elsewhere || excluded || lacks_images { "fallback" } else { "preferred" };
            prop_assert_eq!(lease.account_id.0, expected);
            prop_assert!(ledger.verify_invariants().is_ok());
        }
    }

    #[test]
    fn restore_leases_filters_expired_advances_next_token_and_recomputes_counts() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("claude:a", ProviderKind::Claude));
        ledger.upsert_account(make_account("codex:b", ProviderKind::Codex));

        let leases = vec![
            Lease {
                token: LeaseToken(10),
                session_id: SessionId("s-expired".into()),
                host_id: HostId("mac-1".into()),
                account_id: AccountId("claude:a".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
                acquired_at_secs: 100,
                expires_at_secs: 200, // expired at now=200
            },
            Lease {
                token: LeaseToken(11),
                session_id: SessionId("s-live-frontier".into()),
                host_id: HostId("mac-1".into()),
                account_id: AccountId("claude:a".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
                acquired_at_secs: 150,
                expires_at_secs: 300,
            },
            Lease {
                token: LeaseToken(15),
                session_id: SessionId("s-live-standard".into()),
                host_id: HostId("mac-1".into()),
                account_id: AccountId("claude:a".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Standard,
                acquired_at_secs: 160,
                expires_at_secs: 350,
            },
            Lease {
                token: LeaseToken(20),
                session_id: SessionId("s-orphan".into()),
                host_id: HostId("mac-1".into()),
                account_id: AccountId("missing:account".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Standard,
                acquired_at_secs: 160,
                expires_at_secs: 350,
            },
        ];

        ledger.restore_leases(leases, 200);
        ledger.verify_invariants().unwrap();

        assert!(ledger.get_lease(LeaseToken(10)).is_none());
        assert!(ledger.get_lease(LeaseToken(11)).is_some());
        assert!(ledger.get_lease(LeaseToken(15)).is_some());
        assert!(ledger.get_lease(LeaseToken(20)).is_none());

        let acc = ledger.get_account(&AccountId("claude:a".into())).unwrap();
        assert_eq!(acc.active_sessions, 2);
        assert_eq!(acc.active_frontier_sessions, 1);

        // Even orphaned/expired records retain their previously observed fence.
        let policy = RoutingPolicy::default();
        let next = ledger
            .acquire(
                &make_req("s-new", ProviderKind::Codex, ModelTier::Frontier),
                210,
                &policy,
            )
            .expect("acquire next lease");
        assert_eq!(next.token, LeaseToken(21));
        ledger.verify_invariants().unwrap();
    }

    #[test]
    fn restore_watermark_survives_released_leases_and_exhaustion_fails_closed() {
        let mut ledger = PoolLedger::new();
        ledger.upsert_account(make_account("claude:a", ProviderKind::Claude));
        let request = make_req("s", ProviderKind::Claude, ModelTier::Standard);
        let first = ledger
            .acquire(&request, 100, &RoutingPolicy::default())
            .unwrap();
        ledger.release(first.token);
        let snapshot = ledger.snapshot(101);
        assert!(snapshot.leases.is_empty());
        let mut restored = PoolLedger::new();
        restored.upsert_account(make_account("claude:a", ProviderKind::Claude));
        restored
            .restore_token_watermark(snapshot.metadata["lease_token_watermark"].parse().unwrap());
        let next = restored
            .acquire(&request, 101, &RoutingPolicy::default())
            .unwrap();
        assert!(next.token > first.token);
        restored.restore_token_watermark(u64::MAX);
        assert!(
            restored
                .acquire(&request, 102, &RoutingPolicy::default())
                .is_none()
        );
        restored.verify_invariants().unwrap();
    }

    #[derive(Debug, Clone)]
    enum LedgerOp {
        Acquire {
            session_idx: u8,
            provider: ProviderKind,
            tier: ModelTier,
            ttl: u64,
        },
        Renew {
            token_idx: usize,
            ttl: u64,
        },
        Release {
            token_idx: usize,
        },
        Expire {
            advance_secs: u64,
        },
        Upsert {
            acc_idx: usize,
        },
        Restart,
    }

    fn arb_op() -> impl Strategy<Value = LedgerOp> {
        prop_oneof![
            (
                0u8..8,
                prop_oneof![
                    Just(ProviderKind::Claude),
                    Just(ProviderKind::Codex),
                    Just(ProviderKind::Antigravity),
                ],
                prop_oneof![
                    Just(ModelTier::Frontier),
                    Just(ModelTier::Standard),
                    Just(ModelTier::Hydrogen),
                ],
                1u64..120,
            )
                .prop_map(|(session_idx, provider, tier, ttl)| LedgerOp::Acquire {
                    session_idx,
                    provider,
                    tier,
                    ttl,
                }),
            (0usize..32, 1u64..120).prop_map(|(token_idx, ttl)| LedgerOp::Renew { token_idx, ttl }),
            (0usize..32).prop_map(|token_idx| LedgerOp::Release { token_idx }),
            (0u64..80).prop_map(|advance_secs| LedgerOp::Expire { advance_secs }),
            (0usize..4).prop_map(|acc_idx| LedgerOp::Upsert { acc_idx }),
            Just(LedgerOp::Restart),
        ]
    }

    proptest! {
        #[test]
        fn lease_conservation_across_arbitrary_sequences(
            ops in prop::collection::vec(arb_op(), 1..100)
        ) {
            let mut ledger = PoolLedger::new();
            let accounts = [
                make_account("claude-a", ProviderKind::Claude),
                make_account("claude-b", ProviderKind::Claude),
                make_account("codex-a", ProviderKind::Codex),
                make_account("agy-a", ProviderKind::Antigravity),
            ];
            for acc in &accounts {
                ledger.upsert_account(acc.clone());
            }

            let policy = RoutingPolicy::default();
            let mut now = 1_000u64;
            let mut issued_tokens: Vec<LeaseToken> = Vec::new();
            let mut last_token = 0u64;

            for op in ops {
                match op {
                    LedgerOp::Acquire { session_idx, provider, tier, ttl } => {
                        let mut req = make_req(&format!("sess-{session_idx}"), provider, tier);
                        req.ttl_secs = ttl;
                        if let Some(lease) = ledger.acquire(&req, now, &policy) {
                            prop_assert!(lease.token.0 > last_token, "tokens must be strictly monotonic");
                            last_token = lease.token.0;
                            issued_tokens.push(lease.token);
                        }
                    }
                    LedgerOp::Renew { token_idx, ttl } => {
                        if !issued_tokens.is_empty() {
                            let token = issued_tokens[token_idx % issued_tokens.len()];
                            let _ = ledger.renew(token, now, ttl);
                        }
                    }
                    LedgerOp::Release { token_idx } => {
                        if !issued_tokens.is_empty() {
                            let token = issued_tokens[token_idx % issued_tokens.len()];
                            let _ = ledger.release(token);
                        }
                    }
                    LedgerOp::Expire { advance_secs } => {
                        now = now.saturating_add(advance_secs);
                        let _ = ledger.expire_stale(now);
                    }
                    LedgerOp::Upsert { acc_idx } => {
                        let mut acc = accounts[acc_idx % accounts.len()].clone();
                        acc.active_sessions = 42;
                        acc.active_frontier_sessions = 42;
                        ledger.upsert_account(acc);
                    }
                    LedgerOp::Restart => {
                        let snapshot = ledger.snapshot(now);
                        let mut restored = PoolLedger::new();
                        for account in snapshot.accounts { restored.upsert_account(account); }
                        restored.restore_token_watermark(snapshot.metadata["lease_token_watermark"].parse().unwrap());
                        restored.restore_leases(snapshot.leases, now);
                        ledger = restored;
                    }
                }
                prop_assert!(ledger.verify_invariants().is_ok());
            }

            // Expire far in the future: all leases must drain and all counts return to 0.
            let _ = ledger.expire_stale(u64::MAX);
            prop_assert!(ledger.leases().next().is_none());
            for acc in ledger.accounts() {
                prop_assert_eq!(acc.active_sessions, 0);
                prop_assert_eq!(acc.active_frontier_sessions, 0);
            }
            prop_assert!(ledger.verify_invariants().is_ok());
        }
    }
}
