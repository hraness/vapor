//! Seeded fault injection configuration and deterministic RNG wrapper.

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// Configurable probabilities for deterministic fault injection in DST runs.
#[derive(Debug, Clone, PartialEq)]
pub struct FaultConfig {
    /// Probability that a pool RPC (acquire/renew) is dropped due to network partition.
    pub network_drop_prob: f64,
    /// Probability that a tick experiences clock skew / lease expiry jump.
    pub clock_skew_prob: f64,
    /// Maximum virtual seconds added during a clock-skew jump.
    pub max_clock_skew_secs: u64,
    /// Probability that a staged replacement immediately hits a provider limit on boot.
    pub replacement_limit_on_boot_prob: f64,
    /// Probability that a staged replacement times out before admission.
    pub replacement_timeout_prob: f64,
    /// Probability that the user types directly into the replacement mid-swap (`KeepTypedReplacement`).
    pub replacement_user_typed_prob: f64,
    /// Probability that the original session's transcript advances past its watermark (`NoStaleOriginalStop`).
    pub original_transcript_advanced_prob: f64,
    /// Probability that the original account's quota renews mid-swap (`NoStaleOriginalStop`).
    pub original_quota_renewed_prob: f64,
    /// Probability that a user queues a prompt on a given tick (`NoLostQueuedPrompts`).
    pub queued_prompt_prob: f64,
    /// Probability that a newly queued prompt includes images (constraining account eligibility).
    pub queued_prompt_image_prob: f64,
    /// Probability that VT byte streams are fragmented into random small chunks.
    pub vt_fragment_prob: f64,
    /// Probability that a running session hits a provider limit on a tick.
    pub limit_trigger_prob: f64,
    /// Probability that a limited account recovers to `Ready` on a tick.
    pub account_recovery_prob: f64,
}

impl Default for FaultConfig {
    fn default() -> Self {
        Self {
            network_drop_prob: 0.08,
            clock_skew_prob: 0.05,
            max_clock_skew_secs: 90,
            replacement_limit_on_boot_prob: 0.12,
            replacement_timeout_prob: 0.08,
            replacement_user_typed_prob: 0.15,
            original_transcript_advanced_prob: 0.12,
            original_quota_renewed_prob: 0.10,
            queued_prompt_prob: 0.25,
            queued_prompt_image_prob: 0.30,
            vt_fragment_prob: 0.60,
            limit_trigger_prob: 0.25,
            account_recovery_prob: 0.20,
        }
    }
}

impl FaultConfig {
    /// High-stress fault profile designed to aggressively exercise every edge case and invariant.
    #[must_use]
    pub fn aggressive() -> Self {
        Self {
            network_drop_prob: 0.18,
            clock_skew_prob: 0.15,
            max_clock_skew_secs: 180,
            replacement_limit_on_boot_prob: 0.22,
            replacement_timeout_prob: 0.15,
            replacement_user_typed_prob: 0.25,
            original_transcript_advanced_prob: 0.20,
            original_quota_renewed_prob: 0.18,
            queued_prompt_prob: 0.40,
            queued_prompt_image_prob: 0.35,
            vt_fragment_prob: 0.85,
            limit_trigger_prob: 0.35,
            account_recovery_prob: 0.25,
        }
    }

    /// Clean baseline profile with no injected faults (only normal limit triggers and recovery).
    #[must_use]
    pub fn none() -> Self {
        Self {
            network_drop_prob: 0.0,
            clock_skew_prob: 0.0,
            max_clock_skew_secs: 0,
            replacement_limit_on_boot_prob: 0.0,
            replacement_timeout_prob: 0.0,
            replacement_user_typed_prob: 0.0,
            original_transcript_advanced_prob: 0.0,
            original_quota_renewed_prob: 0.0,
            queued_prompt_prob: 0.15,
            queued_prompt_image_prob: 0.0,
            vt_fragment_prob: 0.0,
            limit_trigger_prob: 0.30,
            account_recovery_prob: 0.30,
        }
    }
}

/// Deterministic fault injector backed by [`ChaCha8Rng`].
#[derive(Debug, Clone)]
pub struct FaultInjector {
    config: FaultConfig,
    rng: ChaCha8Rng,
}

impl FaultInjector {
    /// Creates a new deterministic fault injector seeded from `seed`.
    #[must_use]
    pub fn new(seed: u64, config: FaultConfig) -> Self {
        Self {
            config,
            rng: ChaCha8Rng::seed_from_u64(seed),
        }
    }

    /// Returns a reference to the active [`FaultConfig`].
    #[must_use]
    pub fn config(&self) -> &FaultConfig {
        &self.config
    }

    fn hit(&mut self, prob: f64) -> bool {
        let clamped = prob.clamp(0.0, 1.0);
        if clamped <= 0.0 {
            return false;
        }
        if clamped >= 1.0 {
            return true;
        }
        self.rng.random_bool(clamped)
    }

    pub fn network_dropped(&mut self) -> bool {
        self.hit(self.config.network_drop_prob)
    }

    pub fn clock_skew_secs(&mut self) -> u64 {
        if self.config.max_clock_skew_secs > 0 && self.hit(self.config.clock_skew_prob) {
            self.rng.random_range(1..=self.config.max_clock_skew_secs)
        } else {
            0
        }
    }

    pub fn replacement_limit_on_boot(&mut self) -> bool {
        self.hit(self.config.replacement_limit_on_boot_prob)
    }

    pub fn replacement_timed_out(&mut self) -> bool {
        self.hit(self.config.replacement_timeout_prob)
    }

    pub fn replacement_user_typed(&mut self) -> bool {
        self.hit(self.config.replacement_user_typed_prob)
    }

    pub fn original_transcript_advanced(&mut self) -> bool {
        self.hit(self.config.original_transcript_advanced_prob)
    }

    pub fn original_quota_renewed(&mut self) -> bool {
        self.hit(self.config.original_quota_renewed_prob)
    }

    pub fn should_queue_prompt(&mut self) -> bool {
        self.hit(self.config.queued_prompt_prob)
    }

    pub fn prompt_has_images(&mut self) -> bool {
        self.hit(self.config.queued_prompt_image_prob)
    }

    pub fn should_trigger_limit(&mut self) -> bool {
        self.hit(self.config.limit_trigger_prob)
    }

    pub fn should_recover_account(&mut self) -> bool {
        self.hit(self.config.account_recovery_prob)
    }

    /// Splits a VT byte payload into deterministic random small chunks when fragmentation triggers.
    pub fn fragment_bytes<'a>(&mut self, data: &'a [u8]) -> Vec<&'a [u8]> {
        if data.is_empty() || !self.hit(self.config.vt_fragment_prob) {
            return vec![data];
        }
        let mut chunks = Vec::new();
        let mut offset = 0;
        while offset < data.len() {
            let max_chunk = (data.len() - offset).min(7);
            let len = self.rng.random_range(1..=max_chunk);
            chunks.push(&data[offset..offset + len]);
            offset += len;
        }
        chunks
    }
}
