//! Deterministic multi-host Rex mesh simulator (`SimWorld`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use vapor_core::rotation::retired_token;
use vapor_core::{
    Clock, InPlaceRotation, PoolLedger, RotationEffect, RotationInput, RotationPhase,
    RoutingPolicy, TraceEvent,
};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, BasisPoints, HandoffBundle,
    HostId, LeaseToken, ModelTier, PoolSnapshot, ProviderKind, QueuedPrompt, QuotaWindow,
    SessionId, SwapEpoch, TranscriptWatermark, UsageSnapshot,
};
use vapor_vt::{
    AntigravityState, ClaudeCodeState, CodexState, ProviderKind as VtProviderKind,
    ScreenClassification, VtScreen, classify,
};

use crate::clock::SimClock;
use crate::faults::{FaultConfig, FaultInjector};

const DEFAULT_LEASE_TTL_SECS: u64 = 120;
const TICK_STEP_SECS: u64 = 5;
const WEEK_SECS: u64 = 604_800;
const FIVE_H_SECS: u64 = 18_000;

/// Summary report produced by a deterministic simulation run.
#[derive(Debug, Clone)]
pub struct SimReport {
    pub seed: u64,
    pub ticks: usize,
    pub final_now_secs: u64,
    pub total_events: usize,
    pub total_swaps_committed: u64,
    pub total_withdrawals: u64,
    pub total_typed_replacements_kept: u64,
    pub total_prompts_queued: u64,
    pub total_prompts_delivered: u64,
    pub total_vt_limits_detected: u64,
    pub total_network_drops: u64,
    pub total_lease_expirations: u64,
    pub session_traces: BTreeMap<SessionId, Vec<TraceEvent>>,
}

impl SimReport {
    /// Returns the longest per-session `TraceEvent` stream (deterministic tie-break by `SessionId`).
    #[must_use]
    pub fn primary_trace(&self) -> &[TraceEvent] {
        self.session_traces
            .values()
            .max_by_key(|v| v.len())
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

struct SimSession {
    session_id: SessionId,
    host_id: HostId,
    provider: ProviderKind,
    tier: ModelTier,
    rotation: InPlaceRotation,
    screen: VtScreen,
    replacement_screen: Option<VtScreen>,
    transcript_bytes: u64,
    pending_lease_exclude: Option<Vec<AccountId>>,
    typed_tokens: BTreeSet<LeaseToken>,
    expected_queued_ids: Vec<String>,
    last_swap_epoch: SwapEpoch,
    traces: Vec<TraceEvent>,
    next_prompt_seq: u64,
    next_handoff_seq: u64,
}

/// Multi-host deterministic simulation world sharing one `PoolLedger`.
pub struct SimWorld {
    seed: u64,
    clock: SimClock,
    faults: FaultInjector,
    ledger: PoolLedger,
    policy: RoutingPolicy,
    sessions: Vec<SimSession>,
    ticks_executed: usize,
    total_swaps_committed: u64,
    total_withdrawals: u64,
    total_typed_replacements_kept: u64,
    total_prompts_queued: u64,
    total_prompts_delivered: u64,
    total_vt_limits_detected: u64,
    total_network_drops: u64,
    total_lease_expirations: u64,
}

impl SimWorld {
    /// Constructs a deterministic 3-host Rex mesh (`mac-laptop`, `mac-mini`, `linux-dev`)
    /// with Claude, Codex, and host-pinned Antigravity accounts.
    #[must_use]
    pub fn new(seed: u64, fault_config: FaultConfig) -> Self {
        let clock = SimClock::default();
        let now = clock.now_secs();
        let faults = FaultInjector::new(seed, fault_config);
        let policy = RoutingPolicy::default();
        let mut ledger = PoolLedger::new();

        // Shared Claude and Codex accounts plus host-pinned Antigravity accounts.
        let accounts = [
            make_account("claude-a", ProviderKind::Claude, None, true, now, 15, 25),
            make_account("claude-b", ProviderKind::Claude, None, true, now, 30, 40),
            make_account("claude-c", ProviderKind::Claude, None, false, now, 10, 20),
            make_account("codex-a", ProviderKind::Codex, None, true, now, 20, 35),
            make_account("codex-b", ProviderKind::Codex, None, true, now, 40, 50),
            make_account(
                "agy-laptop",
                ProviderKind::Antigravity,
                Some("mac-laptop"),
                true,
                now,
                10,
                15,
            ),
            make_account(
                "agy-mini",
                ProviderKind::Antigravity,
                Some("mac-mini"),
                true,
                now,
                12,
                18,
            ),
            make_account(
                "agy-linux",
                ProviderKind::Antigravity,
                Some("linux-dev"),
                true,
                now,
                14,
                22,
            ),
        ];
        for acc in accounts {
            ledger.upsert_account(acc);
        }

        let session_specs = [
            (
                "sess-laptop",
                "mac-laptop",
                ProviderKind::Claude,
                ModelTier::Frontier,
            ),
            (
                "sess-mini",
                "mac-mini",
                ProviderKind::Codex,
                ModelTier::Frontier,
            ),
            (
                "sess-linux",
                "linux-dev",
                ProviderKind::Claude,
                ModelTier::Standard,
            ),
        ];

        let mut sessions = Vec::with_capacity(session_specs.len());
        for (sess_name, host_name, provider, tier) in session_specs {
            let session_id = SessionId(sess_name.to_string());
            let host_id = HostId(host_name.to_string());
            let req = AcquireLeaseRequest {
                session_id: session_id.clone(),
                host_id: host_id.clone(),
                provider,
                tier,
                exclude_accounts: vec![],
                allow_model_fallback: true,
                allow_cross_provider: true,
                has_queued_images: false,
                ttl_secs: DEFAULT_LEASE_TTL_SECS,
            };
            let initial_lease = ledger.acquire(&req, now, &policy);
            let actual_provider = initial_lease.as_ref().map_or(provider, |l| l.provider);
            let actual_tier = initial_lease.as_ref().map_or(tier, |l| l.tier);

            sessions.push(SimSession {
                session_id,
                host_id,
                provider: actual_provider,
                tier: actual_tier,
                rotation: InPlaceRotation::new(initial_lease),
                screen: VtScreen::new(12, 60, 16),
                replacement_screen: None,
                transcript_bytes: 1_024,
                pending_lease_exclude: None,
                typed_tokens: BTreeSet::new(),
                expected_queued_ids: Vec::new(),
                last_swap_epoch: SwapEpoch(0),
                traces: Vec::new(),
                next_prompt_seq: 1,
                next_handoff_seq: 1,
            });
        }

        let world = Self {
            seed,
            clock,
            faults,
            ledger,
            policy,
            sessions,
            ticks_executed: 0,
            total_swaps_committed: 0,
            total_withdrawals: 0,
            total_typed_replacements_kept: 0,
            total_prompts_queued: 0,
            total_prompts_delivered: 0,
            total_vt_limits_detected: 0,
            total_network_drops: 0,
            total_lease_expirations: 0,
        };
        world.verify_all_invariants();
        world
    }

    /// Advances the simulation by `ticks` ticks, checking all invariants after every tick.
    pub fn run(&mut self, ticks: usize) {
        for _ in 0..ticks {
            self.step_tick();
            self.verify_all_invariants();
        }
    }

    /// Captures a live [`PoolSnapshot`] from the underlying pool ledger at the current simulation clock.
    #[must_use]
    pub fn snapshot(&self) -> PoolSnapshot {
        self.ledger.snapshot(self.clock.now_secs())
    }

    /// Consumes or snapshots the current simulation state into a [`SimReport`].
    #[must_use]
    pub fn report(&self) -> SimReport {
        let mut session_traces = BTreeMap::new();
        let mut total_events = 0usize;
        for sess in &self.sessions {
            total_events += sess.traces.len();
            session_traces.insert(sess.session_id.clone(), sess.traces.clone());
        }
        SimReport {
            seed: self.seed,
            ticks: self.ticks_executed,
            final_now_secs: self.clock.now_secs(),
            total_events,
            total_swaps_committed: self.total_swaps_committed,
            total_withdrawals: self.total_withdrawals,
            total_typed_replacements_kept: self.total_typed_replacements_kept,
            total_prompts_queued: self.total_prompts_queued,
            total_prompts_delivered: self.total_prompts_delivered,
            total_vt_limits_detected: self.total_vt_limits_detected,
            total_network_drops: self.total_network_drops,
            total_lease_expirations: self.total_lease_expirations,
            session_traces,
        }
    }

    /// Executes a single deterministic simulation tick across the mesh.
    pub fn step_tick(&mut self) {
        self.ticks_executed += 1;

        // 1) Advance virtual time, optionally injecting clock skew.
        self.clock.advance_secs(TICK_STEP_SECS);
        let skew = self.faults.clock_skew_secs();
        if skew > 0 {
            self.clock.advance_secs(skew);
        }
        let now = Clock::now_secs(&self.clock);

        // 2) Expire stale leases and probabilistically recover limited accounts.
        let expired = self.ledger.expire_stale(now);
        self.total_lease_expirations += expired.len() as u64;

        let limited_ids: Vec<AccountId> = self
            .ledger
            .accounts()
            .filter(|a| matches!(a.readiness, AccountReadiness::Limited { .. }))
            .map(|a| a.id.clone())
            .collect();
        for id in limited_ids {
            if self.faults.should_recover_account()
                && let Some(mut acc) = self.ledger.get_account(&id).cloned()
            {
                acc.readiness = AccountReadiness::Ready;
                self.ledger.upsert_account(acc);
            }
        }

        // 3) Advance each session in deterministic order.
        let session_count = self.sessions.len();
        for idx in 0..session_count {
            self.step_session(idx, now);
        }
    }

    fn step_session(&mut self, idx: usize, now: u64) {
        // 3a) Renew active lease if present and network is not partitioned.
        if let Some(active_tok) = self.sessions[idx].rotation.active_lease().map(|l| l.token) {
            if self.faults.network_dropped() {
                self.total_network_drops += 1;
            } else {
                let _ = self.ledger.renew(active_tok, now, DEFAULT_LEASE_TTL_SECS);
            }
        }

        // 3b) Maybe enqueue a user prompt (with or without images) in any phase.
        if self.faults.should_queue_prompt() {
            let seq = self.sessions[idx].next_prompt_seq;
            self.sessions[idx].next_prompt_seq += 1;
            let has_images = self.faults.prompt_has_images();
            let prompt = QueuedPrompt {
                id: format!("{}-p-{seq}", self.sessions[idx].session_id.0),
                text: format!("queued prompt #{seq}"),
                has_images,
                queued_at_secs: now,
            };
            self.sessions[idx]
                .expected_queued_ids
                .push(prompt.id.clone());
            self.total_prompts_queued += 1;
            self.apply_rotation_step(idx, RotationInput::UserQueuedPrompt { prompt });
        }

        // 3c) Drive state machine according to current phase.
        let phase = self.sessions[idx].rotation.phase();
        match phase {
            RotationPhase::Running => self.step_running(idx, now),
            RotationPhase::LookingForAccount => self.step_looking_for_account(idx, now),
            RotationPhase::StagingReplacement | RotationPhase::AwaitingAdmission => {
                self.step_awaiting_admission(idx, now);
            }
            RotationPhase::ConfirmingOriginal => self.step_confirming_original(idx, now),
            RotationPhase::SwappingInPlace | RotationPhase::Withdrawing => {}
        }
    }

    fn step_running(&mut self, idx: usize, now: u64) {
        let provider = self.sessions[idx].provider;
        if self.faults.should_trigger_limit() {
            let payload = vt_limit_payload(provider);
            let chunks = self.faults.fragment_bytes(payload);
            for chunk in chunks {
                self.sessions[idx].screen.feed(chunk);
            }
            let cls = classify(to_vt_provider(provider), &self.sessions[idx].screen);
            let limit_observed = match (provider, cls) {
                (
                    ProviderKind::Claude,
                    ScreenClassification::ClaudeCode(ClaudeCodeState::LimitDialog),
                ) => true,
                (
                    ProviderKind::Codex,
                    ScreenClassification::Codex(CodexState::UsageLimitRefusal),
                ) => true,
                // Antigravity limit detection is driven by quota/usage rather than a VT dialog.
                (ProviderKind::Antigravity, _) => true,
                _ => false,
            };
            assert!(
                limit_observed,
                "VT limit payload for {:?} failed to classify as limit: {:?}",
                provider, cls
            );
            self.total_vt_limits_detected += 1;

            if let Some(active_acc_id) = self.sessions[idx]
                .rotation
                .active_lease()
                .map(|l| l.account_id.clone())
                && let Some(mut acc) = self.ledger.get_account(&active_acc_id).cloned()
            {
                acc.readiness = AccountReadiness::Limited {
                    resets_at_secs: Some(now.saturating_add(3_600)),
                    reason: "simulated provider limit".to_string(),
                };
                self.ledger.upsert_account(acc);
            }

            let watermark = TranscriptWatermark {
                path: format!("/tmp/{}.jsonl", self.sessions[idx].session_id.0),
                inode: (idx as u64) + 100,
                byte_len: self.sessions[idx].transcript_bytes,
            };
            self.apply_rotation_step(
                idx,
                RotationInput::LimitDetected {
                    now_secs: now,
                    watermark: Some(watermark),
                    reason: format!("{} limit detected", provider.as_str()),
                },
            );
        } else {
            let payload = vt_working_payload(provider);
            let chunks = self.faults.fragment_bytes(payload);
            for chunk in chunks {
                self.sessions[idx].screen.feed(chunk);
            }
            self.sessions[idx].transcript_bytes =
                self.sessions[idx].transcript_bytes.saturating_add(64);
        }
    }

    fn step_looking_for_account(&mut self, idx: usize, now: u64) {
        if self.faults.network_dropped() {
            self.total_network_drops += 1;
            return;
        }

        let exclude = self.sessions[idx]
            .pending_lease_exclude
            .clone()
            .unwrap_or_default();
        let has_queued_images = self.sessions[idx]
            .rotation
            .queued_prompts()
            .iter()
            .any(|p| p.has_images);
        let req = AcquireLeaseRequest {
            session_id: self.sessions[idx].session_id.clone(),
            host_id: self.sessions[idx].host_id.clone(),
            provider: self.sessions[idx].provider,
            tier: self.sessions[idx].tier,
            exclude_accounts: exclude,
            allow_model_fallback: true,
            allow_cross_provider: true,
            has_queued_images,
            ttl_secs: DEFAULT_LEASE_TTL_SECS,
        };

        if let Some(lease) = self.ledger.acquire(&req, now, &self.policy) {
            // Assert host pinning & image capability constraints on the acquired account.
            let acc = self
                .ledger
                .get_account(&lease.account_id)
                .expect("acquired lease must reference an enrolled account");
            if let Some(pinned) = &acc.pinned_host {
                assert_eq!(
                    pinned, &self.sessions[idx].host_id,
                    "acquired host-pinned account on wrong host"
                );
            }
            if has_queued_images {
                assert!(
                    acc.supports_images,
                    "acquired non-image-capable account when queued prompts contain images"
                );
            }

            let source_account = self.sessions[idx]
                .rotation
                .active_lease()
                .map_or_else(|| AccountId("none".to_string()), |l| l.account_id.clone());
            let handoff_seq = self.sessions[idx].next_handoff_seq;
            self.sessions[idx].next_handoff_seq += 1;
            let handoff = HandoffBundle {
                handoff_id: format!("{}-ho-{handoff_seq}", self.sessions[idx].session_id.0),
                session_id: self.sessions[idx].session_id.clone(),
                cwd: "/workspace".to_string(),
                source_provider: self.sessions[idx].provider,
                source_account,
                target_provider: lease.provider,
                target_account: lease.account_id.clone(),
                active_prompt: None,
                recent_turns: vec![],
                redacted_screen_tail: self.sessions[idx].screen.tail_text(8),
                staged_transcript_path: None,
                watermark: self.sessions[idx].rotation.watermark().cloned(),
                continuation_prompt: format!("Continue session after handoff #{handoff_seq}"),
            };

            self.apply_rotation_step(
                idx,
                RotationInput::ReplacementLeased {
                    now_secs: now,
                    lease,
                    handoff,
                },
            );
        } else {
            self.apply_rotation_step(
                idx,
                RotationInput::NoAccountAvailable {
                    now_secs: now,
                    reason: "no eligible ready account".to_string(),
                },
            );
        }
    }

    fn step_awaiting_admission(&mut self, idx: usize, now: u64) {
        // Optional user keystroke into the replacement before admission/commit.
        if self.faults.replacement_user_typed() {
            if let Some(tok) = self.sessions[idx].rotation.pending_lease().map(|l| l.token) {
                self.sessions[idx].typed_tokens.insert(tok);
            }
            self.apply_rotation_step(idx, RotationInput::ReplacementUserTyped { now_secs: now });
        }

        let pending_provider = self.sessions[idx]
            .rotation
            .pending_lease()
            .map_or(self.sessions[idx].provider, |l| l.provider);

        if self.faults.replacement_limit_on_boot() {
            let payload = vt_limit_payload(pending_provider);
            let chunks = self.faults.fragment_bytes(payload);
            if let Some(rep_screen) = self.sessions[idx].replacement_screen.as_mut() {
                for chunk in chunks {
                    rep_screen.feed(chunk);
                }
            }
            if let Some(pending_acc_id) = self.sessions[idx]
                .rotation
                .pending_lease()
                .map(|l| l.account_id.clone())
                && let Some(mut acc) = self.ledger.get_account(&pending_acc_id).cloned()
            {
                acc.readiness = AccountReadiness::Limited {
                    resets_at_secs: Some(now.saturating_add(3_600)),
                    reason: "replacement limited on boot".to_string(),
                };
                self.ledger.upsert_account(acc);
            }
            self.apply_rotation_step(
                idx,
                RotationInput::ReplacementLimited {
                    now_secs: now,
                    reason: "replacement hit limit on boot".to_string(),
                },
            );
        } else if self.faults.replacement_timed_out() {
            self.apply_rotation_step(idx, RotationInput::ReplacementTimedOut { now_secs: now });
        } else {
            let payload = vt_ready_payload(pending_provider);
            let chunks = self.faults.fragment_bytes(payload);
            if let Some(rep_screen) = self.sessions[idx].replacement_screen.as_mut() {
                for chunk in chunks {
                    rep_screen.feed(chunk);
                }
                let cls = classify(to_vt_provider(pending_provider), rep_screen);
                let is_ready = matches!(
                    cls,
                    ScreenClassification::ClaudeCode(ClaudeCodeState::EmptyInputBox)
                        | ScreenClassification::Codex(CodexState::EmptyInputBox)
                        | ScreenClassification::Antigravity(AntigravityState::EmptyInputBox)
                );
                assert!(
                    is_ready,
                    "VT ready payload for {:?} failed to classify as EmptyInputBox: {:?}",
                    pending_provider, cls
                );
            }
            self.apply_rotation_step(idx, RotationInput::ReplacementAdmitted { now_secs: now });
        }
    }

    fn step_confirming_original(&mut self, idx: usize, now: u64) {
        if self.faults.replacement_user_typed() {
            if let Some(tok) = self.sessions[idx].rotation.pending_lease().map(|l| l.token) {
                self.sessions[idx].typed_tokens.insert(tok);
            }
            self.apply_rotation_step(idx, RotationInput::ReplacementUserTyped { now_secs: now });
        }

        let transcript_advanced = if self.faults.original_transcript_advanced() {
            self.sessions[idx].transcript_bytes =
                self.sessions[idx].transcript_bytes.saturating_add(128);
            self.sessions[idx]
                .rotation
                .watermark()
                .is_none_or(|wm| self.sessions[idx].transcript_bytes > wm.byte_len)
        } else {
            false
        };

        let quota_renewed = self.faults.original_quota_renewed();
        let active_recovered = self.sessions[idx]
            .rotation
            .active_lease()
            .and_then(|l| self.ledger.get_account(&l.account_id))
            .is_some_and(|acc| acc.readiness == AccountReadiness::Ready);
        let still_limited = !quota_renewed && !active_recovered;

        self.apply_rotation_step(
            idx,
            RotationInput::OriginalCheckResult {
                now_secs: now,
                still_limited,
                transcript_advanced,
                quota_renewed,
            },
        );
    }

    fn apply_rotation_step(&mut self, idx: usize, input: RotationInput) {
        let phase_before = self.sessions[idx].rotation.phase();
        let prev_epoch = self.sessions[idx].last_swap_epoch;

        let (effects, trace) = self.sessions[idx].rotation.step(input.clone());
        self.sessions[idx].traces.push(trace);

        // 1) Assert KeepTypedReplacement on all emitted effects.
        for eff in &effects {
            if let Some(tok) = retired_token(eff) {
                assert!(
                    !self.sessions[idx].typed_tokens.contains(&tok),
                    "KeepTypedReplacement violated: typed replacement {:?} was retired",
                    tok
                );
            }
        }

        // 2) Apply effects to ledger & session state, asserting invariants.
        let mut committed = false;
        for eff in effects {
            match eff {
                RotationEffect::EmitOsc7501 { .. } | RotationEffect::ShowInlineNotice { .. } => {}
                RotationEffect::RequestReplacementLease { exclude } => {
                    self.sessions[idx].pending_lease_exclude = Some(exclude);
                }
                RotationEffect::StageAndSpawnReplacement { .. } => {
                    self.sessions[idx].pending_lease_exclude = None;
                    self.sessions[idx].replacement_screen = Some(VtScreen::new(12, 60, 16));
                }
                RotationEffect::CheckOriginalBeforeStop => {}
                RotationEffect::CommitInPlaceSwap {
                    new_epoch,
                    new_lease,
                    deliver_prompts,
                    ..
                } => {
                    committed = true;
                    // NoStaleOriginalStop: commit only from ConfirmingOriginal with safe check.
                    assert_eq!(
                        phase_before,
                        RotationPhase::ConfirmingOriginal,
                        "NoStaleOriginalStop violated: committed from {:?}",
                        phase_before
                    );
                    assert!(
                        matches!(
                            input,
                            RotationInput::OriginalCheckResult {
                                still_limited: true,
                                transcript_advanced: false,
                                quota_renewed: false,
                                ..
                            }
                        ),
                        "NoStaleOriginalStop violated: committed on unsafe input {:?}",
                        input
                    );

                    // MonotonicSwapEpoch: strictly +1 on commit.
                    assert_eq!(
                        new_epoch.0,
                        prev_epoch.0 + 1,
                        "MonotonicSwapEpoch violated: {} -> {}",
                        prev_epoch.0,
                        new_epoch.0
                    );
                    self.sessions[idx].last_swap_epoch = new_epoch;

                    // NoLostQueuedPrompts: continuation first, then all queued prompts in order.
                    assert!(
                        !deliver_prompts.is_empty()
                            && deliver_prompts[0].id.starts_with("continuation:"),
                        "NoLostQueuedPrompts violated: missing continuation prompt"
                    );
                    let delivered_user_ids: Vec<String> =
                        deliver_prompts[1..].iter().map(|p| p.id.clone()).collect();
                    assert_eq!(
                        delivered_user_ids, self.sessions[idx].expected_queued_ids,
                        "NoLostQueuedPrompts violated: delivered prompt IDs mismatch"
                    );
                    self.total_prompts_delivered += delivered_user_ids.len() as u64;
                    self.sessions[idx].expected_queued_ids.clear();

                    self.sessions[idx].provider = new_lease.provider;
                    self.sessions[idx].tier = new_lease.tier;
                    if let Some(rep_screen) = self.sessions[idx].replacement_screen.take() {
                        self.sessions[idx].screen = rep_screen;
                    }
                    self.sessions[idx].pending_lease_exclude = None;
                    self.total_swaps_committed += 1;
                }
                RotationEffect::RetireUntypedReplacement { lease_token, .. } => {
                    self.sessions[idx].replacement_screen = None;
                    let _ = self.ledger.release(lease_token);
                    self.total_withdrawals += 1;
                }
                RotationEffect::ReleaseTypedReplacement { lease_token } => {
                    self.sessions[idx].replacement_screen = None;
                    // Detached replacement runs independently; release its pending lease from this pane.
                    let _ = self.ledger.release(lease_token);
                    self.total_typed_replacements_kept += 1;
                    self.total_withdrawals += 1;
                }
                RotationEffect::ReleaseLease { lease_token } => {
                    let _ = self.ledger.release(lease_token);
                }
            }
        }

        // 3) Post-step MonotonicSwapEpoch & NoLostQueuedPrompts checks.
        let current_epoch = self.sessions[idx].rotation.swap_epoch();
        if !committed {
            assert_eq!(
                current_epoch, prev_epoch,
                "MonotonicSwapEpoch violated: epoch changed without CommitInPlaceSwap"
            );
            let actual_ids: Vec<String> = self.sessions[idx]
                .rotation
                .queued_prompts()
                .iter()
                .map(|p| p.id.clone())
                .collect();
            assert_eq!(
                actual_ids, self.sessions[idx].expected_queued_ids,
                "NoLostQueuedPrompts violated: queued prompts altered without commit"
            );
        } else {
            assert!(
                self.sessions[idx].rotation.queued_prompts().is_empty(),
                "NoLostQueuedPrompts violated: queued prompts not drained on commit"
            );
        }
    }

    /// Verifies all pool and session invariants.
    pub fn verify_all_invariants(&self) {
        self.ledger
            .verify_invariants()
            .expect("PoolLedger invariants violated");

        for sess in &self.sessions {
            assert_eq!(
                sess.rotation.swap_epoch(),
                sess.last_swap_epoch,
                "MonotonicSwapEpoch mismatch for session {}",
                sess.session_id.0
            );
            let actual_ids: Vec<String> = sess
                .rotation
                .queued_prompts()
                .iter()
                .map(|p| p.id.clone())
                .collect();
            assert_eq!(
                actual_ids, sess.expected_queued_ids,
                "NoLostQueuedPrompts mismatch for session {}",
                sess.session_id.0
            );
        }
    }
}

/// Runs a 100% deterministic simulation for `seed` over `ticks` ticks with `faults`.
#[must_use]
pub fn run_seed(seed: u64, ticks: usize, faults: FaultConfig) -> SimReport {
    let mut world = SimWorld::new(seed, faults);
    world.run(ticks);
    world.report()
}

/// Writes a slice of [`TraceEvent`] records to `path` in the exact JSONL format
/// expected by `specs/validate_trace.py`.
pub fn write_trace_jsonl(path: &Path, traces: &[TraceEvent]) -> std::io::Result<()> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    for event in traces {
        serde_json::to_writer(&mut writer, event)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        writer.write_all(b"\n")?;
    }
    writer.flush()
}

fn make_account(
    id: &str,
    provider: ProviderKind,
    pinned_host: Option<&str>,
    supports_images: bool,
    now: u64,
    five_h_pct: u8,
    weekly_pct: u8,
) -> AccountRecord {
    AccountRecord {
        id: AccountId(id.to_string()),
        label: id.to_string(),
        provider,
        pinned_host: pinned_host.map(|h| HostId(h.to_string())),
        config_dir: None,
        readiness: AccountReadiness::Ready,
        usage: Some(UsageSnapshot {
            observed_at_secs: now,
            five_hour: Some(QuotaWindow {
                used: BasisPoints::from_percent(five_h_pct),
                resets_at_secs: Some(now.saturating_add(FIVE_H_SECS / 2)),
                window_secs: FIVE_H_SECS,
            }),
            weekly: Some(QuotaWindow {
                used: BasisPoints::from_percent(weekly_pct),
                resets_at_secs: Some(now.saturating_add(WEEK_SECS / 2)),
                window_secs: WEEK_SECS,
            }),
            groups: vec![],
            earned_reset_available: false,
        }),
        active_sessions: 0,
        active_frontier_sessions: 0,
        supports_images,
    }
}

const fn to_vt_provider(provider: ProviderKind) -> VtProviderKind {
    match provider {
        ProviderKind::Claude => VtProviderKind::ClaudeCode,
        ProviderKind::Codex => VtProviderKind::Codex,
        ProviderKind::Antigravity => VtProviderKind::Antigravity,
    }
}

const fn vt_limit_payload(provider: ProviderKind) -> &'static [u8] {
    match provider {
        ProviderKind::Claude => {
            b"\x1b[2J\x1b[H\x1b[31mYou've reached your usage limit for today.\x1b[0m\r\n5-hour limit reached."
        }
        ProviderKind::Codex => {
            "\x1b[2J\x1b[H■ You’ve hit your usage limit. Try again later.\r\n".as_bytes()
        }
        ProviderKind::Antigravity => {
            b"\x1b[2J\x1b[HQuota exhausted for current Antigravity group.\r\n"
        }
    }
}

const fn vt_ready_payload(provider: ProviderKind) -> &'static [u8] {
    match provider {
        ProviderKind::Claude => {
            "\x1b[2J\x1b[H╭────────────╮\r\n│ ❯          │\r\n╰────────────╯".as_bytes()
        }
        ProviderKind::Codex => "\x1b[2J\x1b[H› Ask Codex\r\n".as_bytes(),
        ProviderKind::Antigravity => "\x1b[2J\x1b[H│ > │\r\n".as_bytes(),
    }
}

const fn vt_working_payload(provider: ProviderKind) -> &'static [u8] {
    match provider {
        ProviderKind::Claude => "\x1b[2J\x1b[H✽ Thinking… (esc to interrupt)\r\n".as_bytes(),
        ProviderKind::Codex => "\x1b[2J\x1b[H⠋ Working... (esc to interrupt)\r\n".as_bytes(),
        ProviderKind::Antigravity => "\x1b[2J\x1b[H⠹ Generating… (Esc to cancel)\r\n".as_bytes(),
    }
}
