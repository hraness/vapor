//! Pure zero-I/O `InPlaceRotation` state machine matching `specs/InPlaceRotation.tla`.

use vapor_proto::{
    AccountId, HandoffBundle, Lease, LeaseToken, QueuedPrompt, SwapEpoch, TranscriptWatermark,
};

use crate::contracts::{OscStatus, RotationEffect, RotationInput, RotationPhase, TraceEvent};

/// Pure deterministic state machine governing in-place account rotation inside a single pane.
#[derive(Debug, Clone)]
pub struct InPlaceRotation {
    phase: RotationPhase,
    swap_epoch: SwapEpoch,
    step_count: u64,
    active_lease: Option<Lease>,
    pending_lease: Option<Lease>,
    pending_handoff: Option<HandoffBundle>,
    watermark: Option<TranscriptWatermark>,
    replacement_user_typed: bool,
    tried_accounts: Vec<AccountId>,
    queued_prompts: Vec<QueuedPrompt>,
}

impl InPlaceRotation {
    /// Creates a new rotation state machine in `RotationPhase::Running` at `SwapEpoch(0)`.
    pub fn new(initial_lease: Option<Lease>) -> Self {
        Self {
            phase: RotationPhase::Running,
            swap_epoch: SwapEpoch(0),
            step_count: 0,
            active_lease: initial_lease,
            pending_lease: None,
            pending_handoff: None,
            watermark: None,
            replacement_user_typed: false,
            tried_accounts: Vec::new(),
            queued_prompts: Vec::new(),
        }
    }

    pub fn phase(&self) -> RotationPhase {
        self.phase
    }

    pub fn swap_epoch(&self) -> SwapEpoch {
        self.swap_epoch
    }

    pub fn step_count(&self) -> u64 {
        self.step_count
    }

    pub fn active_lease(&self) -> Option<&Lease> {
        self.active_lease.as_ref()
    }

    pub fn pending_lease(&self) -> Option<&Lease> {
        self.pending_lease.as_ref()
    }

    pub fn watermark(&self) -> Option<&TranscriptWatermark> {
        self.watermark.as_ref()
    }

    pub fn replacement_user_typed(&self) -> bool {
        self.replacement_user_typed
    }

    pub fn queued_prompts(&self) -> &[QueuedPrompt] {
        &self.queued_prompts
    }

    /// Advances the state machine by one input event, returning deterministic effects
    /// and a `TraceEvent` suitable for TLA+ trace validation.
    pub fn step(&mut self, input: RotationInput) -> (Vec<RotationEffect>, TraceEvent) {
        let phase_before = self.phase;
        self.step_count = self.step_count.saturating_add(1);
        let mut effects = Vec::new();

        match &input {
            RotationInput::UserQueuedPrompt { prompt } => {
                // NoLostQueuedPrompts: deduplicate by ID, preserve insertion order in all phases.
                if self.queued_prompts.iter().all(|p| p.id != prompt.id) {
                    self.queued_prompts.push(prompt.clone());
                }
            }

            RotationInput::LimitDetected {
                watermark, reason, ..
            } => {
                if self.phase == RotationPhase::Running {
                    self.watermark = watermark.clone();
                    self.tried_accounts.clear();
                    if let Some(active) = &self.active_lease {
                        self.tried_accounts.push(active.account_id.clone());
                    }
                    self.replacement_user_typed = false;
                    self.phase = RotationPhase::LookingForAccount;

                    effects.push(RotationEffect::EmitOsc7501 {
                        status: OscStatus::Working,
                        message: Some(format!("Rotating account: {reason}")),
                    });
                    effects.push(RotationEffect::RequestReplacementLease {
                        exclude: self.tried_accounts.clone(),
                    });
                }
            }

            RotationInput::ReplacementLeased { lease, handoff, .. } => {
                if self.phase == RotationPhase::LookingForAccount {
                    if !self.tried_accounts.contains(&lease.account_id) {
                        self.tried_accounts.push(lease.account_id.clone());
                    }
                    self.pending_lease = Some(lease.clone());
                    self.pending_handoff = Some(handoff.clone());
                    self.replacement_user_typed = false;
                    self.phase = RotationPhase::AwaitingAdmission;

                    effects.push(RotationEffect::StageAndSpawnReplacement {
                        lease: lease.clone(),
                        handoff: handoff.clone(),
                    });
                } else {
                    // Stale/unexpected lease: release immediately to prevent leaks.
                    effects.push(RotationEffect::ReleaseLease {
                        lease_token: lease.token,
                    });
                }
            }

            RotationInput::NoAccountAvailable { reason, .. } => {
                if self.phase == RotationPhase::LookingForAccount {
                    self.watermark = None;
                    self.tried_accounts.clear();
                    self.replacement_user_typed = false;
                    self.phase = RotationPhase::Running;

                    effects.push(RotationEffect::EmitOsc7501 {
                        status: OscStatus::Blocked,
                        message: Some(reason.clone()),
                    });
                    effects.push(RotationEffect::ShowInlineNotice {
                        text: format!("No replacement account available: {reason}"),
                    });
                }
            }

            RotationInput::ReplacementUserTyped { .. } => {
                if matches!(
                    self.phase,
                    RotationPhase::StagingReplacement
                        | RotationPhase::AwaitingAdmission
                        | RotationPhase::ConfirmingOriginal
                ) && self.pending_lease.is_some()
                {
                    self.replacement_user_typed = true;
                }
            }

            RotationInput::ReplacementAdmitted { .. } => {
                if matches!(
                    self.phase,
                    RotationPhase::StagingReplacement | RotationPhase::AwaitingAdmission
                ) && self.pending_lease.is_some()
                {
                    self.phase = RotationPhase::ConfirmingOriginal;
                    effects.push(RotationEffect::CheckOriginalBeforeStop);
                }
            }

            RotationInput::ReplacementLimited { .. } => {
                if matches!(
                    self.phase,
                    RotationPhase::StagingReplacement
                        | RotationPhase::AwaitingAdmission
                        | RotationPhase::ConfirmingOriginal
                ) {
                    if let Some(cleanup) = self.take_pending_cleanup_effect() {
                        effects.push(cleanup);
                    }
                    self.phase = RotationPhase::LookingForAccount;
                    effects.push(RotationEffect::RequestReplacementLease {
                        exclude: self.tried_accounts.clone(),
                    });
                }
            }

            RotationInput::ReplacementTimedOut { .. } => {
                if matches!(
                    self.phase,
                    RotationPhase::StagingReplacement
                        | RotationPhase::AwaitingAdmission
                        | RotationPhase::ConfirmingOriginal
                ) {
                    if let Some(cleanup) = self.take_pending_cleanup_effect() {
                        effects.push(cleanup);
                    }
                    self.watermark = None;
                    self.tried_accounts.clear();
                    self.phase = RotationPhase::Running;

                    effects.push(RotationEffect::EmitOsc7501 {
                        status: OscStatus::Blocked,
                        message: Some("Replacement admission timed out".to_string()),
                    });
                    effects.push(RotationEffect::ShowInlineNotice {
                        text: "Account rotation timed out; staying on current session.".to_string(),
                    });
                }
            }

            RotationInput::OriginalCheckResult {
                now_secs,
                still_limited,
                transcript_advanced,
                quota_renewed,
            } => {
                if self.phase == RotationPhase::ConfirmingOriginal {
                    // NoStaleOriginalStop: withdraw if original recovered or made progress.
                    let must_withdraw = *transcript_advanced || *quota_renewed || !*still_limited;
                    if must_withdraw {
                        if let Some(cleanup) = self.take_pending_cleanup_effect() {
                            effects.push(cleanup);
                        }
                        self.watermark = None;
                        self.tried_accounts.clear();
                        self.phase = RotationPhase::Running;

                        effects.push(RotationEffect::EmitOsc7501 {
                            status: OscStatus::Working,
                            message: Some(
                                "Original session recovered; rotation withdrawn".to_string(),
                            ),
                        });
                        effects.push(RotationEffect::ShowInlineNotice {
                            text: "Original session recovered; staying on current account."
                                .to_string(),
                        });
                    } else if let Some(new_lease) = self.pending_lease.take() {
                        let handoff = self.pending_handoff.take();
                        let old_lease = self.active_lease.replace(new_lease.clone());

                        // MonotonicSwapEpoch: increment strictly on CommitInPlaceSwap.
                        self.swap_epoch = SwapEpoch(
                            self.swap_epoch
                                .0
                                .checked_add(1)
                                .expect("swap epoch overflow"),
                        );

                        // NoLostQueuedPrompts: prepend continuation prompt, then queued prompts in order.
                        let mut deliver_prompts = Vec::with_capacity(self.queued_prompts.len() + 1);
                        if let Some(h) = handoff
                            && !h.continuation_prompt.is_empty()
                        {
                            deliver_prompts.push(QueuedPrompt {
                                id: format!("continuation:{}", h.handoff_id),
                                text: h.continuation_prompt,
                                has_images: false,
                                queued_at_secs: *now_secs,
                            });
                        }
                        deliver_prompts.append(&mut self.queued_prompts);

                        let banner = format!(
                            "Switched to {} ({}) [epoch {}]",
                            new_lease.account_id.0,
                            new_lease.provider.as_str(),
                            self.swap_epoch.0
                        );

                        self.replacement_user_typed = false;
                        self.watermark = None;
                        self.tried_accounts.clear();
                        self.phase = RotationPhase::Running;

                        if let Some(old) = old_lease {
                            effects.push(RotationEffect::ReleaseLease {
                                lease_token: old.token,
                            });
                        }
                        effects.push(RotationEffect::CommitInPlaceSwap {
                            new_epoch: self.swap_epoch,
                            new_lease,
                            deliver_prompts,
                            banner,
                        });
                        effects.push(RotationEffect::EmitOsc7501 {
                            status: OscStatus::Working,
                            message: Some(format!("Swapped to epoch {}", self.swap_epoch.0)),
                        });
                    }
                }
            }
        }

        let trace = TraceEvent {
            step: self.step_count,
            phase_before,
            phase_after: self.phase,
            swap_epoch: self.swap_epoch,
            active_lease: self.active_lease.as_ref().map(|l| l.token),
            pending_lease: self.pending_lease.as_ref().map(|l| l.token),
            queued_count: self.queued_prompts.len(),
            input,
        };

        (effects, trace)
    }

    /// Consumes the pending replacement and emits either `ReleaseTypedReplacement`
    /// (`KeepTypedReplacement`) or `RetireUntypedReplacement`.
    fn take_pending_cleanup_effect(&mut self) -> Option<RotationEffect> {
        let lease = self.pending_lease.take()?;
        let handoff = self.pending_handoff.take();
        let typed = self.replacement_user_typed;
        self.replacement_user_typed = false;

        if typed {
            Some(RotationEffect::ReleaseTypedReplacement {
                lease_token: lease.token,
            })
        } else {
            let discard_handoff_id = handoff.map(|h| h.handoff_id).unwrap_or_default();
            Some(RotationEffect::RetireUntypedReplacement {
                lease_token: lease.token,
                discard_handoff_id,
            })
        }
    }
}

/// Helper for tests and trace validators: returns the `LeaseToken` retired by an effect, if any.
pub fn retired_token(effect: &RotationEffect) -> Option<LeaseToken> {
    match effect {
        RotationEffect::RetireUntypedReplacement { lease_token, .. } => Some(*lease_token),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeSet;
    use vapor_proto::{HostId, ModelTier, ProviderKind, SessionId};

    fn make_lease(token: u64, account: &str) -> Lease {
        Lease {
            token: LeaseToken(token),
            session_id: SessionId("sess-1".into()),
            host_id: HostId("host-1".into()),
            account_id: AccountId(account.into()),
            provider: ProviderKind::Claude,
            tier: ModelTier::Frontier,
            acquired_at_secs: 100,
            expires_at_secs: 400,
        }
    }

    fn make_handoff(id: &str, from: &str, to: &str) -> HandoffBundle {
        HandoffBundle {
            handoff_id: id.into(),
            session_id: SessionId("sess-1".into()),
            cwd: "/tmp".into(),
            source_provider: ProviderKind::Claude,
            source_account: AccountId(from.into()),
            target_provider: ProviderKind::Claude,
            target_account: AccountId(to.into()),
            active_prompt: None,
            recent_turns: vec![],
            redacted_screen_tail: String::new(),
            staged_transcript_path: None,
            watermark: None,
            continuation_prompt: format!("Continue from handoff {id}"),
        }
    }

    fn make_prompt(id: &str, text: &str) -> QueuedPrompt {
        QueuedPrompt {
            id: id.into(),
            text: text.into(),
            has_images: false,
            queued_at_secs: 120,
        }
    }

    #[test]
    fn happy_path_commit_increments_epoch_and_delivers_prompts_in_order() {
        let mut sm = InPlaceRotation::new(Some(make_lease(1, "acc-a")));

        // Queue duplicate + distinct prompts.
        let _ = sm.step(RotationInput::UserQueuedPrompt {
            prompt: make_prompt("p1", "first"),
        });
        let _ = sm.step(RotationInput::UserQueuedPrompt {
            prompt: make_prompt("p1", "first-dup"),
        });
        let _ = sm.step(RotationInput::UserQueuedPrompt {
            prompt: make_prompt("p2", "second"),
        });
        assert_eq!(sm.queued_prompts().len(), 2);

        let (eff, trace) = sm.step(RotationInput::LimitDetected {
            now_secs: 100,
            watermark: None,
            reason: "5h limit".into(),
        });
        assert_eq!(trace.phase_before, RotationPhase::Running);
        assert_eq!(trace.phase_after, RotationPhase::LookingForAccount);
        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::RequestReplacementLease { exclude } if exclude == &vec![AccountId("acc-a".into())]
        )));

        let (eff, trace) = sm.step(RotationInput::ReplacementLeased {
            now_secs: 101,
            lease: make_lease(2, "acc-b"),
            handoff: make_handoff("h-1", "acc-a", "acc-b"),
        });
        assert_eq!(trace.phase_after, RotationPhase::AwaitingAdmission);
        assert!(
            eff.iter()
                .any(|e| matches!(e, RotationEffect::StageAndSpawnReplacement { .. }))
        );

        let (eff, trace) = sm.step(RotationInput::ReplacementAdmitted { now_secs: 102 });
        assert_eq!(trace.phase_after, RotationPhase::ConfirmingOriginal);
        assert_eq!(eff, vec![RotationEffect::CheckOriginalBeforeStop]);

        let (eff, trace) = sm.step(RotationInput::OriginalCheckResult {
            now_secs: 103,
            still_limited: true,
            transcript_advanced: false,
            quota_renewed: false,
        });
        assert_eq!(trace.phase_after, RotationPhase::Running);
        assert_eq!(trace.swap_epoch, SwapEpoch(1));
        assert_eq!(sm.active_lease().unwrap().token, LeaseToken(2));
        assert!(sm.queued_prompts().is_empty());

        let commit = eff.iter().find_map(|e| match e {
            RotationEffect::CommitInPlaceSwap {
                new_epoch,
                deliver_prompts,
                ..
            } => Some((*new_epoch, deliver_prompts.clone())),
            _ => None,
        });
        let (epoch, delivered) = commit.expect("expected CommitInPlaceSwap");
        assert_eq!(epoch, SwapEpoch(1));
        let ids: Vec<&str> = delivered.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["continuation:h-1", "p1", "p2"]);
        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::ReleaseLease {
                lease_token: LeaseToken(1)
            }
        )));
    }

    #[test]
    fn no_stale_original_stop_withdraws_and_preserves_queued_prompts() {
        for (still_limited, transcript_advanced, quota_renewed) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            let mut sm = InPlaceRotation::new(Some(make_lease(1, "acc-a")));
            let _ = sm.step(RotationInput::UserQueuedPrompt {
                prompt: make_prompt("p1", "keep me"),
            });
            let _ = sm.step(RotationInput::LimitDetected {
                now_secs: 100,
                watermark: None,
                reason: "limit".into(),
            });
            let _ = sm.step(RotationInput::ReplacementLeased {
                now_secs: 101,
                lease: make_lease(2, "acc-b"),
                handoff: make_handoff("h-1", "acc-a", "acc-b"),
            });
            let _ = sm.step(RotationInput::ReplacementAdmitted { now_secs: 102 });
            let (eff, trace) = sm.step(RotationInput::OriginalCheckResult {
                now_secs: 103,
                still_limited,
                transcript_advanced,
                quota_renewed,
            });

            assert_eq!(trace.phase_after, RotationPhase::Running);
            assert_eq!(sm.swap_epoch(), SwapEpoch(0));
            assert_eq!(sm.active_lease().unwrap().token, LeaseToken(1));
            assert_eq!(sm.queued_prompts().len(), 1);
            assert!(eff.iter().any(|e| matches!(
                e,
                RotationEffect::RetireUntypedReplacement {
                    lease_token: LeaseToken(2),
                    discard_handoff_id,
                } if discard_handoff_id == "h-1"
            )));
            assert!(
                !eff.iter()
                    .any(|e| matches!(e, RotationEffect::CommitInPlaceSwap { .. }))
            );
        }
    }

    #[test]
    fn keep_typed_replacement_releases_instead_of_retiring() {
        let mut sm = InPlaceRotation::new(Some(make_lease(1, "acc-a")));
        let _ = sm.step(RotationInput::LimitDetected {
            now_secs: 100,
            watermark: None,
            reason: "limit".into(),
        });
        let _ = sm.step(RotationInput::ReplacementLeased {
            now_secs: 101,
            lease: make_lease(2, "acc-b"),
            handoff: make_handoff("h-1", "acc-a", "acc-b"),
        });
        let _ = sm.step(RotationInput::ReplacementUserTyped { now_secs: 102 });
        let _ = sm.step(RotationInput::ReplacementAdmitted { now_secs: 103 });
        let (eff, _) = sm.step(RotationInput::OriginalCheckResult {
            now_secs: 104,
            still_limited: false,
            transcript_advanced: true,
            quota_renewed: false,
        });

        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::ReleaseTypedReplacement {
                lease_token: LeaseToken(2)
            }
        )));
        assert!(
            !eff.iter()
                .any(|e| matches!(e, RotationEffect::RetireUntypedReplacement { .. }))
        );
    }

    #[test]
    fn replacement_limited_retries_excluding_failed_account() {
        let mut sm = InPlaceRotation::new(Some(make_lease(1, "acc-a")));
        let _ = sm.step(RotationInput::LimitDetected {
            now_secs: 100,
            watermark: None,
            reason: "limit".into(),
        });
        let _ = sm.step(RotationInput::ReplacementLeased {
            now_secs: 101,
            lease: make_lease(2, "acc-b"),
            handoff: make_handoff("h-1", "acc-a", "acc-b"),
        });
        let (eff, trace) = sm.step(RotationInput::ReplacementLimited {
            now_secs: 102,
            reason: "b also limited".into(),
        });

        assert_eq!(trace.phase_after, RotationPhase::LookingForAccount);
        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::RetireUntypedReplacement {
                lease_token: LeaseToken(2),
                ..
            }
        )));
        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::RequestReplacementLease { exclude }
                if exclude.contains(&AccountId("acc-a".into()))
                    && exclude.contains(&AccountId("acc-b".into()))
        )));
    }

    #[test]
    fn replacement_timeout_and_no_account_available_preserve_queued_prompts() {
        let mut sm = InPlaceRotation::new(Some(make_lease(1, "acc-a")));
        let _ = sm.step(RotationInput::UserQueuedPrompt {
            prompt: make_prompt("p1", "keep"),
        });
        let _ = sm.step(RotationInput::LimitDetected {
            now_secs: 100,
            watermark: None,
            reason: "limit".into(),
        });
        let (eff, trace) = sm.step(RotationInput::NoAccountAvailable {
            now_secs: 101,
            reason: "pool empty".into(),
        });
        assert_eq!(trace.phase_after, RotationPhase::Running);
        assert_eq!(sm.queued_prompts().len(), 1);
        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::EmitOsc7501 {
                status: OscStatus::Blocked,
                ..
            }
        )));

        // Unexpected ReplacementLeased while Running must immediately release the lease.
        let (eff, _) = sm.step(RotationInput::ReplacementLeased {
            now_secs: 102,
            lease: make_lease(9, "acc-z"),
            handoff: make_handoff("h-9", "acc-a", "acc-z"),
        });
        assert_eq!(
            eff,
            vec![RotationEffect::ReleaseLease {
                lease_token: LeaseToken(9)
            }]
        );

        // Start again and time out with user having typed in replacement.
        let _ = sm.step(RotationInput::LimitDetected {
            now_secs: 103,
            watermark: None,
            reason: "limit".into(),
        });
        let _ = sm.step(RotationInput::ReplacementLeased {
            now_secs: 104,
            lease: make_lease(10, "acc-b"),
            handoff: make_handoff("h-10", "acc-a", "acc-b"),
        });
        let _ = sm.step(RotationInput::ReplacementUserTyped { now_secs: 105 });
        let (eff, trace) = sm.step(RotationInput::ReplacementTimedOut { now_secs: 106 });
        assert_eq!(trace.phase_after, RotationPhase::Running);
        assert_eq!(sm.queued_prompts().len(), 1);
        assert!(eff.iter().any(|e| matches!(
            e,
            RotationEffect::ReleaseTypedReplacement {
                lease_token: LeaseToken(10)
            }
        )));
    }

    #[derive(Debug, Clone)]
    enum FuzzEvent {
        LimitDetected,
        ReplacementLeased {
            acc_idx: u8,
        },
        NoAccountAvailable,
        ReplacementAdmitted,
        ReplacementLimited,
        ReplacementTimedOut,
        ReplacementUserTyped,
        OriginalCheck {
            still_limited: bool,
            transcript_advanced: bool,
            quota_renewed: bool,
        },
        UserQueuedPrompt {
            id_idx: u8,
        },
    }

    fn arb_fuzz_event() -> impl Strategy<Value = FuzzEvent> {
        prop_oneof![
            Just(FuzzEvent::LimitDetected),
            (0u8..6).prop_map(|acc_idx| FuzzEvent::ReplacementLeased { acc_idx }),
            Just(FuzzEvent::NoAccountAvailable),
            Just(FuzzEvent::ReplacementAdmitted),
            Just(FuzzEvent::ReplacementLimited),
            Just(FuzzEvent::ReplacementTimedOut),
            Just(FuzzEvent::ReplacementUserTyped),
            (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
                |(still_limited, transcript_advanced, quota_renewed)| FuzzEvent::OriginalCheck {
                    still_limited,
                    transcript_advanced,
                    quota_renewed,
                }
            ),
            (0u8..12).prop_map(|id_idx| FuzzEvent::UserQueuedPrompt { id_idx }),
        ]
    }

    proptest! {
        #[test]
        fn safety_invariants_hold_for_arbitrary_event_sequences(
            events in prop::collection::vec(arb_fuzz_event(), 1..120)
        ) {
            let mut sm = InPlaceRotation::new(Some(make_lease(1, "acc-0")));
            let mut next_token = 2u64;
            let mut typed_tokens: BTreeSet<LeaseToken> = BTreeSet::new();
            let mut expected_queued_ids: Vec<String> = Vec::new();
            let mut prev_epoch = sm.swap_epoch();

            for (i, ev) in events.into_iter().enumerate() {
                let now = 1_000 + i as u64;
                let input = match ev {
                    FuzzEvent::LimitDetected => RotationInput::LimitDetected {
                        now_secs: now,
                        watermark: None,
                        reason: "limit".into(),
                    },
                    FuzzEvent::ReplacementLeased { acc_idx } => {
                        let tok = next_token;
                        next_token += 1;
                        let acc = format!("acc-{acc_idx}");
                        RotationInput::ReplacementLeased {
                            now_secs: now,
                            lease: make_lease(tok, &acc),
                            handoff: make_handoff(&format!("h-{tok}"), "acc-0", &acc),
                        }
                    }
                    FuzzEvent::NoAccountAvailable => RotationInput::NoAccountAvailable {
                        now_secs: now,
                        reason: "none".into(),
                    },
                    FuzzEvent::ReplacementAdmitted => {
                        RotationInput::ReplacementAdmitted { now_secs: now }
                    }
                    FuzzEvent::ReplacementLimited => RotationInput::ReplacementLimited {
                        now_secs: now,
                        reason: "rep-limit".into(),
                    },
                    FuzzEvent::ReplacementTimedOut => {
                        RotationInput::ReplacementTimedOut { now_secs: now }
                    }
                    FuzzEvent::ReplacementUserTyped => {
                        if let Some(pending) = sm.pending_lease() {
                            typed_tokens.insert(pending.token);
                        }
                        RotationInput::ReplacementUserTyped { now_secs: now }
                    }
                    FuzzEvent::OriginalCheck {
                        still_limited,
                        transcript_advanced,
                        quota_renewed,
                    } => RotationInput::OriginalCheckResult {
                        now_secs: now,
                        still_limited,
                        transcript_advanced,
                        quota_renewed,
                    },
                    FuzzEvent::UserQueuedPrompt { id_idx } => {
                        let id = format!("prompt-{id_idx}");
                        if !expected_queued_ids.contains(&id) {
                            expected_queued_ids.push(id.clone());
                        }
                        RotationInput::UserQueuedPrompt {
                            prompt: make_prompt(&id, "body"),
                        }
                    }
                };

                let phase_before = sm.phase();
                let (effects, trace) = sm.step(input.clone());

                // Trace matches observed transitions.
                prop_assert_eq!(trace.phase_before, phase_before);
                prop_assert_eq!(trace.phase_after, sm.phase());
                prop_assert_eq!(trace.swap_epoch, sm.swap_epoch());

                // KeepTypedReplacement: a typed replacement is NEVER retired.
                for eff in &effects {
                    if let Some(tok) = retired_token(eff) {
                        prop_assert!(
                            !typed_tokens.contains(&tok),
                            "typed replacement {:?} was retired",
                            tok
                        );
                    }
                }

                // Check CommitInPlaceSwap invariants (NoStaleOriginalStop, MonotonicSwapEpoch, NoLostQueuedPrompts).
                let commit = effects.iter().find_map(|e| match e {
                    RotationEffect::CommitInPlaceSwap {
                        new_epoch,
                        deliver_prompts,
                        ..
                    } => Some((*new_epoch, deliver_prompts.clone())),
                    _ => None,
                });

                if let Some((new_epoch, delivered)) = commit {
                    // Must only commit from ConfirmingOriginal with verified still-limited original.
                    prop_assert_eq!(phase_before, RotationPhase::ConfirmingOriginal);
                    let valid_commit_input = matches!(
                        input,
                        RotationInput::OriginalCheckResult {
                            still_limited: true,
                            transcript_advanced: false,
                            quota_renewed: false,
                            ..
                        }
                    );
                    prop_assert!(valid_commit_input);
                    // MonotonicSwapEpoch: strictly +1.
                    prop_assert_eq!(new_epoch.0, prev_epoch.0 + 1);
                    prop_assert_eq!(sm.swap_epoch(), new_epoch);

                    // NoLostQueuedPrompts: continuation prompt first, then every queued prompt in order.
                    prop_assert!(delivered[0].id.starts_with("continuation:"));
                    let delivered_user_ids: Vec<String> =
                        delivered[1..].iter().map(|p| p.id.clone()).collect();
                    prop_assert_eq!(&delivered_user_ids, &expected_queued_ids);
                    expected_queued_ids.clear();
                    prop_assert!(sm.queued_prompts().is_empty());
                } else {
                    // SwapEpoch must never change without CommitInPlaceSwap.
                    prop_assert_eq!(sm.swap_epoch(), prev_epoch);
                    // NoLostQueuedPrompts: queued prompts must remain intact in exact order.
                    let actual_ids: Vec<String> =
                        sm.queued_prompts().iter().map(|p| p.id.clone()).collect();
                    prop_assert_eq!(&actual_ids, &expected_queued_ids);
                }

                prev_epoch = sm.swap_epoch();
            }
        }
    }
}
