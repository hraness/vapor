//! Exact integer pool ranking and limit-handling routing decisions.

use std::cmp::Reverse;
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, BasisPoints, HostId, ModelTier, ProviderKind,
    QuotaWindow,
};

use crate::contracts::{LimitDecision, RoutingPolicy};

/// Fixed-point scaling factor (10^12) for exact integer spare-per-hour-per-load scoring.
const SCORE_SCALE: i128 = 1_000_000_000_000;
const SECS_PER_HOUR: i128 = 3_600;
const FULL_BPS: i128 = 10_000;

/// Coarse quota projection bucket at window renewal.
///
/// Ordered best-first (`Spare < Unknown < Even < Short`) so ascending sort
/// places `Spare > Unknown > Even > Short`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QuotaBucket {
    Spare = 0,
    Unknown = 1,
    Even = 2,
    Short = 3,
}

/// Deterministic, total-order ranking key for an account at a point in time.
///
/// Ascending `Ord` corresponds to highest-priority account first:
/// 1. `demoted_5h`: `false` before `true` (5-hour usage >= 90% strictly demoted).
/// 2. `bucket`: `Spare < Unknown < Even < Short`.
/// 3. `Reverse(spare_per_hour_per_load)`: higher spare-per-hour-per-load first.
/// 4. `active_sessions`: fewer active sessions first.
/// 5. `Reverse(remaining_bps)`: more remaining quota first.
/// 6. `account_id`: lexicographic tie-breaker.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RankKey {
    pub demoted_5h: bool,
    pub bucket: QuotaBucket,
    pub spare_score: Reverse<i128>,
    pub active_sessions: u32,
    pub remaining_bps: Reverse<u16>,
    pub account_id: AccountId,
}

/// Context for deciding how to respond when an active session hits a provider limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitContext {
    pub current_account: AccountId,
    pub current_provider: ProviderKind,
    pub current_tier: ModelTier,
    pub host_id: HostId,
    pub exclude_accounts: Vec<AccountId>,
    pub earned_reset_tried: bool,
    pub has_queued_images: bool,
    pub now_secs: u64,
}

/// Returns `true` if the account's 5-hour usage is at or above 90% (`BasisPoints::NINETY_PERCENT`).
pub fn is_five_hour_demoted(account: &AccountRecord) -> bool {
    account
        .usage
        .as_ref()
        .and_then(|u| u.five_hour.as_ref())
        .is_some_and(|w| w.used >= BasisPoints::NINETY_PERCENT)
}

/// Computes the exact integer projection bucket, load-adjusted spare-per-hour score,
/// and remaining basis points for an account's primary quota window.
fn project_window(
    window: &QuotaWindow,
    now_secs: u64,
    active_sessions: u32,
) -> (QuotaBucket, i128, u16) {
    let remaining_bps = window.used.remaining();

    let Some(resets_at) = window.resets_at_secs else {
        return (QuotaBucket::Unknown, 0, remaining_bps);
    };
    if window.window_secs == 0 {
        return (QuotaBucket::Unknown, 0, remaining_bps);
    }

    let window_secs = window.window_secs;
    let secs_left = resets_at.saturating_sub(now_secs).min(window_secs);

    // Exact cross-multiplication for bucket classification (zero rounding error):
    // remaining_bps / 10_000  vs  secs_left / window_secs
    let lhs = u128::from(remaining_bps) * u128::from(window_secs);
    let rhs = 10_000u128 * u128::from(secs_left);

    let bucket = match lhs.cmp(&rhs) {
        std::cmp::Ordering::Greater => QuotaBucket::Spare,
        std::cmp::Ordering::Equal => QuotaBucket::Even,
        std::cmp::Ordering::Less => QuotaBucket::Short,
    };

    let load = i128::from(active_sessions) + 1;
    let secs_left_eff = i128::from(secs_left.max(1));

    // Scaled spare in units of 10^-12 bps:
    // remaining_bps * SCORE_SCALE - (10_000 * SCORE_SCALE * secs_left) / window_secs
    // Max product: 10^16 * u64::MAX (~1.84e35) < i128::MAX (~1.70e38), never overflows.
    let expected_remaining_scaled =
        (FULL_BPS * SCORE_SCALE * i128::from(secs_left)) / i128::from(window_secs);
    let spare_scaled = (i128::from(remaining_bps) * SCORE_SCALE) - expected_remaining_scaled;

    let score = match bucket {
        QuotaBucket::Spare => {
            // Higher positive spare per hour per load is better.
            let denom = secs_left_eff * load;
            (spare_scaled * SECS_PER_HOUR) / denom
        }
        QuotaBucket::Even | QuotaBucket::Unknown => 0,
        QuotaBucket::Short => {
            // Deficit is negative: more load makes a deficit worse, not better.
            let deficit_per_hour = (spare_scaled * SECS_PER_HOUR) / secs_left_eff;
            deficit_per_hour * load
        }
    };

    (bucket, score, remaining_bps)
}

/// Computes the deterministic `RankKey` for an account at `now_secs`.
pub fn rank_key(account: &AccountRecord, now_secs: u64) -> RankKey {
    let demoted_5h = is_five_hour_demoted(account);

    let primary_window = account
        .usage
        .as_ref()
        .and_then(|u| u.weekly.as_ref().or(u.five_hour.as_ref()));

    let (bucket, score, remaining_bps) = match primary_window {
        Some(w) => project_window(w, now_secs, account.active_sessions),
        None => (QuotaBucket::Unknown, 0, 0),
    };

    RankKey {
        demoted_5h,
        bucket,
        spare_score: Reverse(score),
        active_sessions: account.active_sessions,
        remaining_bps: Reverse(remaining_bps),
        account_id: account.id.clone(),
    }
}

/// Ranks accounts from best candidate to worst using exact integer arithmetic.
///
/// Guarantees a strict, deterministic total order across all accounts.
pub fn rank_accounts<'a>(accounts: &'a [AccountRecord], now_secs: u64) -> Vec<&'a AccountRecord> {
    let mut keyed: Vec<(RankKey, &'a AccountRecord)> = accounts
        .iter()
        .map(|acc| (rank_key(acc, now_secs), acc))
        .collect();
    keyed.sort_by(|(ka, _), (kb, _)| ka.cmp(kb));
    keyed.into_iter().map(|(_, acc)| acc).collect()
}

/// Returns `true` if `account` satisfies basic eligibility constraints for a request.
pub(crate) fn is_account_eligible(
    account: &AccountRecord,
    host_id: &HostId,
    exclude: &[AccountId],
    has_queued_images: bool,
) -> bool {
    if account.readiness != AccountReadiness::Ready {
        return false;
    }
    if exclude.contains(&account.id) {
        return false;
    }
    if let Some(pinned) = &account.pinned_host
        && pinned != host_id
    {
        return false;
    }
    !(has_queued_images && !account.supports_images)
}

/// Returns `true` if `account` may accept an additional `ModelTier::Frontier` session.
pub(crate) fn can_use_frontier(account: &AccountRecord, policy: &RoutingPolicy) -> bool {
    if account.active_frontier_sessions >= policy.frontier_sessions_per_account {
        return false;
    }
    if let Some(weekly) = account.usage.as_ref().and_then(|u| u.weekly.as_ref())
        && weekly.used >= BasisPoints::EIGHTY_PERCENT
    {
        return false;
    }
    true
}

/// Selects the best fallback tier for a cross-provider account.
pub(crate) fn select_cross_provider_tier(
    account: &AccountRecord,
    requested_tier: ModelTier,
    policy: &RoutingPolicy,
) -> ModelTier {
    if requested_tier == ModelTier::Frontier && can_use_frontier(account, policy) {
        ModelTier::Frontier
    } else if account.provider == ProviderKind::Antigravity {
        ModelTier::Hydrogen
    } else {
        ModelTier::Standard
    }
}

/// Decides how to handle a provider limit hit according to the 5-step routing hierarchy:
/// 1. Earned reset on the same account (if available and not yet tried).
/// 2. Same provider, same tier, alternate ready account.
/// 3. Same-provider model fallback (`Frontier` -> `Standard`) if `policy.allow_model_fallback`.
/// 4. Cross-provider fallback if `policy.allow_cross_provider`.
/// 5. Otherwise `LimitDecision::Wait { reason }`.
pub fn decide_on_limit(
    accounts: &[AccountRecord],
    ctx: &LimitContext,
    policy: &RoutingPolicy,
) -> LimitDecision {
    // 1) Earned reset on the same account if available and not yet tried.
    if !ctx.earned_reset_tried
        && let Some(current) = accounts.iter().find(|a| a.id == ctx.current_account)
        && !matches!(
            current.readiness,
            AccountReadiness::Held { .. } | AccountReadiness::SignedOut
        )
        && current
            .usage
            .as_ref()
            .is_some_and(|u| u.earned_reset_available)
    {
        return LimitDecision::RedeemEarnedReset {
            account_id: current.id.clone(),
        };
    }

    let ranked = rank_accounts(accounts, ctx.now_secs);

    let mut alt_exclude = ctx.exclude_accounts.clone();
    if !alt_exclude.contains(&ctx.current_account) {
        alt_exclude.push(ctx.current_account.clone());
    }

    // 2) Same provider, same tier, alternate ready account.
    if let Some(candidate) = ranked.iter().copied().find(|acc| {
        acc.provider == ctx.current_provider
            && is_account_eligible(acc, &ctx.host_id, &alt_exclude, ctx.has_queued_images)
            && (ctx.current_tier != ModelTier::Frontier || can_use_frontier(acc, policy))
    }) {
        return LimitDecision::SwitchAccount {
            account_id: candidate.id.clone(),
            provider: candidate.provider,
            tier: ctx.current_tier,
        };
    }

    // 3) Same-provider model fallback (Frontier -> Standard).
    if policy.allow_model_fallback
        && ctx.current_tier == ModelTier::Frontier
        && let Some(candidate) = ranked.iter().copied().find(|acc| {
            acc.provider == ctx.current_provider
                && is_account_eligible(
                    acc,
                    &ctx.host_id,
                    &ctx.exclude_accounts,
                    ctx.has_queued_images,
                )
        })
    {
        return LimitDecision::SwitchAccount {
            account_id: candidate.id.clone(),
            provider: candidate.provider,
            tier: ModelTier::Standard,
        };
    }

    // 4) Cross-provider fallback.
    if policy.allow_cross_provider
        && let Some(candidate) = ranked.iter().copied().find(|acc| {
            acc.provider != ctx.current_provider
                && is_account_eligible(acc, &ctx.host_id, &alt_exclude, ctx.has_queued_images)
        })
    {
        let tier = select_cross_provider_tier(candidate, ctx.current_tier, policy);
        return LimitDecision::SwitchAccount {
            account_id: candidate.id.clone(),
            provider: candidate.provider,
            tier,
        };
    }

    // 5) No viable candidate; wait.
    LimitDecision::Wait {
        reason: format!(
            "no eligible ready account available for provider {}",
            ctx.current_provider.as_str()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use vapor_proto::UsageSnapshot;

    const WEEK_SECS: u64 = 604_800;
    const FIVE_H_SECS: u64 = 18_000;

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

    fn with_usage(
        mut acc: AccountRecord,
        now: u64,
        five_h_pct: Option<u8>,
        weekly_pct: Option<u8>,
        weekly_secs_left: Option<u64>,
        earned_reset: bool,
    ) -> AccountRecord {
        acc.usage = Some(UsageSnapshot {
            observed_at_secs: now,
            five_hour: five_h_pct.map(|p| QuotaWindow {
                used: BasisPoints::from_percent(p),
                resets_at_secs: Some(now + FIVE_H_SECS / 2),
                window_secs: FIVE_H_SECS,
            }),
            weekly: weekly_pct.map(|p| QuotaWindow {
                used: BasisPoints::from_percent(p),
                resets_at_secs: weekly_secs_left.map(|s| now + s),
                window_secs: WEEK_SECS,
            }),
            groups: vec![],
            earned_reset_available: earned_reset,
        });
        acc
    }

    #[test]
    fn five_hour_demotion_dominates_weekly_spare() {
        let now = 1_000_000;
        // Account A has tons of weekly spare (10% used, half week left) but 90% 5h usage -> demoted.
        let a = with_usage(
            make_account("a", ProviderKind::Claude),
            now,
            Some(90),
            Some(10),
            Some(WEEK_SECS / 2),
            false,
        );
        // Account B is Short on weekly (80% used, half week left) but 5h is 20% -> NOT demoted.
        let b = with_usage(
            make_account("b", ProviderKind::Claude),
            now,
            Some(20),
            Some(80),
            Some(WEEK_SECS / 2),
            false,
        );
        let accounts = vec![a, b];
        let ranked = rank_accounts(&accounts, now);
        assert_eq!(ranked[0].id, AccountId("b".into()));
        assert_eq!(ranked[1].id, AccountId("a".into()));
    }

    #[test]
    fn bucket_ordering_spare_unknown_even_short() {
        let now = 1_000_000;
        let spare = with_usage(
            make_account("z-spare", ProviderKind::Claude),
            now,
            Some(10),
            Some(20),
            Some(WEEK_SECS / 2), // expected 50% remaining, actual 80% -> Spare
            false,
        );
        let unknown = make_account("y-unknown", ProviderKind::Claude);
        let even = with_usage(
            make_account("x-even", ProviderKind::Claude),
            now,
            Some(10),
            Some(50),
            Some(WEEK_SECS / 2), // expected 50% remaining, actual 50% -> Even
            false,
        );
        let short = with_usage(
            make_account("a-short", ProviderKind::Claude),
            now,
            Some(10),
            Some(80),
            Some(WEEK_SECS / 2), // expected 50% remaining, actual 20% -> Short
            false,
        );
        let accounts = vec![short, even, unknown, spare];
        let ranked = rank_accounts(&accounts, now);
        let ids: Vec<&str> = ranked.iter().map(|a| a.id.0.as_str()).collect();
        assert_eq!(ids, vec!["z-spare", "y-unknown", "x-even", "a-short"]);
    }

    #[test]
    fn spare_per_hour_per_load_prefers_higher_rate_and_lower_load() {
        let now = 1_000_000;
        let mut loaded = with_usage(
            make_account("loaded", ProviderKind::Claude),
            now,
            Some(10),
            Some(20),
            Some(WEEK_SECS / 2),
            false,
        );
        loaded.active_sessions = 3;

        let idle = with_usage(
            make_account("idle", ProviderKind::Claude),
            now,
            Some(10),
            Some(20),
            Some(WEEK_SECS / 2),
            false,
        );

        let accounts = vec![loaded, idle];
        let ranked = rank_accounts(&accounts, now);
        assert_eq!(ranked[0].id, AccountId("idle".into()));
        assert_eq!(ranked[1].id, AccountId("loaded".into()));
    }

    #[test]
    fn decide_on_limit_hierarchy_all_five_steps() {
        let now = 1_000_000;
        let policy = RoutingPolicy::default();

        // Step 1: Earned reset on same account.
        let mut current = with_usage(
            make_account("claude-1", ProviderKind::Claude),
            now,
            Some(100),
            Some(40),
            Some(WEEK_SECS / 2),
            true,
        );
        current.readiness = AccountReadiness::Limited {
            resets_at_secs: Some(now + 3600),
            reason: "5h limit".into(),
        };
        let alt = with_usage(
            make_account("claude-2", ProviderKind::Claude),
            now,
            Some(10),
            Some(20),
            Some(WEEK_SECS / 2),
            false,
        );
        let ctx = LimitContext {
            current_account: AccountId("claude-1".into()),
            current_provider: ProviderKind::Claude,
            current_tier: ModelTier::Frontier,
            host_id: HostId("host-1".into()),
            exclude_accounts: vec![],
            earned_reset_tried: false,
            has_queued_images: false,
            now_secs: now,
        };
        assert_eq!(
            decide_on_limit(&[current.clone(), alt.clone()], &ctx, &policy),
            LimitDecision::RedeemEarnedReset {
                account_id: AccountId("claude-1".into())
            }
        );

        // Step 2: Same provider, same tier, alternate ready account (after earned reset tried).
        let mut ctx2 = ctx.clone();
        ctx2.earned_reset_tried = true;
        assert_eq!(
            decide_on_limit(&[current.clone(), alt.clone()], &ctx2, &policy),
            LimitDecision::SwitchAccount {
                account_id: AccountId("claude-2".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Frontier,
            }
        );

        // Step 3: Same-provider model fallback (Frontier -> Standard) when alt is over weekly 80%.
        let alt_high_weekly = with_usage(
            make_account("claude-2", ProviderKind::Claude),
            now,
            Some(10),
            Some(85),
            Some(WEEK_SECS / 2),
            false,
        );
        assert_eq!(
            decide_on_limit(&[current.clone(), alt_high_weekly], &ctx2, &policy),
            LimitDecision::SwitchAccount {
                account_id: AccountId("claude-2".into()),
                provider: ProviderKind::Claude,
                tier: ModelTier::Standard,
            }
        );

        // Step 4: Cross-provider fallback (Antigravity over 80% weekly -> Hydrogen).
        let agy_high_weekly = with_usage(
            make_account("agy-1", ProviderKind::Antigravity),
            now,
            Some(10),
            Some(85),
            Some(WEEK_SECS / 2),
            false,
        );
        assert_eq!(
            decide_on_limit(&[current.clone(), agy_high_weekly], &ctx2, &policy),
            LimitDecision::SwitchAccount {
                account_id: AccountId("agy-1".into()),
                provider: ProviderKind::Antigravity,
                tier: ModelTier::Hydrogen,
            }
        );

        // Step 4b: Cross-provider fallback (Codex under 80% weekly -> Frontier).
        let codex_ready = with_usage(
            make_account("codex-1", ProviderKind::Codex),
            now,
            Some(10),
            Some(30),
            Some(WEEK_SECS / 2),
            false,
        );
        assert_eq!(
            decide_on_limit(&[current.clone(), codex_ready], &ctx2, &policy),
            LimitDecision::SwitchAccount {
                account_id: AccountId("codex-1".into()),
                provider: ProviderKind::Codex,
                tier: ModelTier::Frontier,
            }
        );

        // Step 5: Wait when no account is eligible.
        let decision = decide_on_limit(&[current], &ctx2, &policy);
        assert!(matches!(decision, LimitDecision::Wait { .. }));
    }

    #[test]
    fn decide_on_limit_respects_pinned_host_and_images() {
        let now = 1_000_000;
        let policy = RoutingPolicy::default();
        let mut current = make_account("claude-1", ProviderKind::Claude);
        current.readiness = AccountReadiness::Limited {
            resets_at_secs: None,
            reason: "limited".into(),
        };
        let mut wrong_host = make_account("claude-2", ProviderKind::Claude);
        wrong_host.pinned_host = Some(HostId("other-host".into()));

        let mut no_images = make_account("claude-3", ProviderKind::Claude);
        no_images.supports_images = false;

        let ctx = LimitContext {
            current_account: AccountId("claude-1".into()),
            current_provider: ProviderKind::Claude,
            current_tier: ModelTier::Frontier,
            host_id: HostId("host-1".into()),
            exclude_accounts: vec![],
            earned_reset_tried: true,
            has_queued_images: true,
            now_secs: now,
        };

        let decision = decide_on_limit(&[current, wrong_host, no_images], &ctx, &policy);
        assert!(matches!(decision, LimitDecision::Wait { .. }));
    }

    #[test]
    fn short_bucket_prefers_lower_load_and_tiebreaks_by_account_id() {
        let now = 1_000_000;
        let mut short_loaded = with_usage(
            make_account("a-loaded", ProviderKind::Claude),
            now,
            Some(10),
            Some(80),
            Some(WEEK_SECS / 2),
            false,
        );
        short_loaded.active_sessions = 4;

        let short_idle_b = with_usage(
            make_account("b-idle", ProviderKind::Claude),
            now,
            Some(10),
            Some(80),
            Some(WEEK_SECS / 2),
            false,
        );
        let short_idle_a = with_usage(
            make_account("a-idle", ProviderKind::Claude),
            now,
            Some(10),
            Some(80),
            Some(WEEK_SECS / 2),
            false,
        );

        let accounts = vec![short_loaded, short_idle_b, short_idle_a];
        let ranked = rank_accounts(&accounts, now);
        let ids: Vec<&str> = ranked.iter().map(|a| a.id.0.as_str()).collect();
        assert_eq!(ids, vec!["a-idle", "b-idle", "a-loaded"]);
    }

    #[test]
    fn decide_on_limit_respects_policy_flags_and_frontier_cap() {
        let now = 1_000_000;
        let mut current = make_account("claude-1", ProviderKind::Claude);
        current.readiness = AccountReadiness::Limited {
            resets_at_secs: None,
            reason: "limited".into(),
        };

        let mut capped = make_account("claude-2", ProviderKind::Claude);
        capped.active_frontier_sessions = 2; // at cap

        let codex = make_account("codex-1", ProviderKind::Codex);

        let ctx = LimitContext {
            current_account: AccountId("claude-1".into()),
            current_provider: ProviderKind::Claude,
            current_tier: ModelTier::Frontier,
            host_id: HostId("host-1".into()),
            exclude_accounts: vec![],
            earned_reset_tried: true,
            has_queued_images: false,
            now_secs: now,
        };

        // With model fallback disabled and cross-provider enabled, skips capped claude-2 and switches to codex-1.
        let policy_no_model_fb = RoutingPolicy {
            allow_model_fallback: false,
            allow_cross_provider: true,
            frontier_sessions_per_account: 2,
            preferred_host: None,
        };
        assert_eq!(
            decide_on_limit(
                &[current.clone(), capped.clone(), codex.clone()],
                &ctx,
                &policy_no_model_fb
            ),
            LimitDecision::SwitchAccount {
                account_id: AccountId("codex-1".into()),
                provider: ProviderKind::Codex,
                tier: ModelTier::Frontier,
            }
        );

        // With both fallbacks disabled, must Wait.
        let policy_strict = RoutingPolicy {
            allow_model_fallback: false,
            allow_cross_provider: false,
            frontier_sessions_per_account: 2,
            preferred_host: None,
        };
        assert!(matches!(
            decide_on_limit(&[current, capped, codex], &ctx, &policy_strict),
            LimitDecision::Wait { .. }
        ));
    }

    fn arb_quota_window() -> impl Strategy<Value = Option<QuotaWindow>> {
        prop::option::of(
            (
                0u16..=10_000,
                prop::option::of(0u64..2_000_000),
                0u64..1_000_000,
            )
                .prop_map(|(used, resets_at_secs, window_secs)| QuotaWindow {
                    used: BasisPoints(used),
                    resets_at_secs,
                    window_secs,
                }),
        )
    }

    fn arb_account() -> impl Strategy<Value = AccountRecord> {
        (
            "[a-z]{1,6}",
            prop_oneof![
                Just(ProviderKind::Claude),
                Just(ProviderKind::Codex),
                Just(ProviderKind::Antigravity),
            ],
            prop::option::of((arb_quota_window(), arb_quota_window(), any::<bool>())),
            0u32..32,
            0u32..8,
            any::<bool>(),
        )
            .prop_map(
                |(
                    id,
                    provider,
                    usage,
                    active_sessions,
                    active_frontier_sessions,
                    supports_images,
                )| {
                    AccountRecord {
                        facets: Default::default(),
                        id: AccountId(id.clone()),
                        label: id,
                        provider,
                        host_id: None,
                        pinned_host: None,
                        config_dir: None,
                        readiness: AccountReadiness::Ready,
                        usage: usage.map(|(five_hour, weekly, earned_reset_available)| {
                            UsageSnapshot {
                                observed_at_secs: 1_000_000,
                                five_hour,
                                weekly,
                                groups: vec![],
                                earned_reset_available,
                            }
                        }),
                        active_sessions,
                        active_frontier_sessions,
                        supports_images,
                    }
                },
            )
    }

    proptest! {
        #[test]
        fn rank_key_is_total_order_and_transitive(
            a in arb_account(),
            b in arb_account(),
            c in arb_account(),
            now in 0u64..2_000_000,
        ) {
            let ka = rank_key(&a, now);
            let kb = rank_key(&b, now);
            let kc = rank_key(&c, now);

            // Reflexivity
            prop_assert_eq!(ka.cmp(&ka), std::cmp::Ordering::Equal);
            // Antisymmetry
            prop_assert_eq!(ka.cmp(&kb), kb.cmp(&ka).reverse());
            // Transitivity
            if ka <= kb && kb <= kc {
                prop_assert!(ka <= kc);
            }
        }

        #[test]
        fn rank_accounts_is_deterministic_regardless_of_input_order(
            mut accounts in prop::collection::vec(arb_account(), 1..20),
            now in 0u64..2_000_000,
        ) {
            // Ensure unique IDs for strict determinism comparison.
            for (idx, acc) in accounts.iter_mut().enumerate() {
                acc.id = AccountId(format!("acc-{idx:02}"));
            }
            let forward: Vec<AccountId> = rank_accounts(&accounts, now)
                .into_iter()
                .map(|a| a.id.clone())
                .collect();
            let mut reversed_input = accounts.clone();
            reversed_input.reverse();
            let backward: Vec<AccountId> = rank_accounts(&reversed_input, now)
                .into_iter()
                .map(|a| a.id.clone())
                .collect();
            prop_assert_eq!(forward, backward);
        }

        #[test]
        fn five_hour_demotion_strictly_dominates_all_non_demoted(
            accounts in prop::collection::vec(arb_account(), 1..20),
            now in 0u64..2_000_000,
        ) {
            let ranked = rank_accounts(&accounts, now);
            let mut seen_demoted = false;
            for acc in ranked {
                let demoted = is_five_hour_demoted(acc);
                if seen_demoted {
                    prop_assert!(demoted, "non-demoted account appeared after demoted account");
                }
                if demoted {
                    seen_demoted = true;
                }
            }
        }
    }
}
