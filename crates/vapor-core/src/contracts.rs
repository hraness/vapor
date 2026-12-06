//! Frozen trait and event contracts shared across `vapor-core`, `vapor-vt`,
//! `vapor-providers`, `vapord`, `vapor`, `vapor-sim`, and `specs/` (TLA+).

use serde::{Deserialize, Serialize};
use vapor_proto::{
    AccountId, AccountRecord, AcquireLeaseRequest, HandoffBundle, HostId, Lease, LeaseToken,
    ModelTier, ProviderKind, QueuedPrompt, SessionId, SwapEpoch, TranscriptWatermark,
};

/// Deterministic clock abstraction (real wall clock in production, `SimClock` in DST).
pub trait Clock: Send + Sync {
    fn now_secs(&self) -> u64;
}

/// Phase of an in-place rotation inside a single Rex pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RotationPhase {
    Running,
    LookingForAccount,
    StagingReplacement,
    AwaitingAdmission,
    ConfirmingOriginal,
    SwappingInPlace,
    Withdrawing,
}

/// Inputs feeding the pure `InPlaceRotation` state machine.
/// Names match `specs/InPlaceRotation.tla` actions 1:1 for trace validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum RotationInput {
    LimitDetected {
        now_secs: u64,
        watermark: Option<TranscriptWatermark>,
        reason: String,
    },
    ReplacementLeased {
        now_secs: u64,
        lease: Lease,
        handoff: HandoffBundle,
    },
    NoAccountAvailable {
        now_secs: u64,
        reason: String,
    },
    ReplacementAdmitted {
        now_secs: u64,
    },
    ReplacementLimited {
        now_secs: u64,
        reason: String,
    },
    ReplacementTimedOut {
        now_secs: u64,
    },
    /// User typed directly into the replacement before commit (`KeepTypedReplacement`).
    ReplacementUserTyped {
        now_secs: u64,
    },
    /// Original verification result immediately prior to stopping child A (`NoStaleOriginalStop`).
    OriginalCheckResult {
        now_secs: u64,
        still_limited: bool,
        transcript_advanced: bool,
        quota_renewed: bool,
    },
    UserQueuedPrompt {
        prompt: QueuedPrompt,
    },
}

/// Effects returned by the pure `InPlaceRotation` state machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum RotationEffect {
    EmitOsc7501 {
        status: OscStatus,
        message: Option<String>,
    },
    RequestReplacementLease {
        exclude: Vec<AccountId>,
    },
    StageAndSpawnReplacement {
        lease: Lease,
        handoff: HandoffBundle,
    },
    CheckOriginalBeforeStop,
    CommitInPlaceSwap {
        new_epoch: SwapEpoch,
        new_lease: Lease,
        deliver_prompts: Vec<QueuedPrompt>,
        banner: String,
    },
    RetireUntypedReplacement {
        lease_token: LeaseToken,
        discard_handoff_id: String,
    },
    ReleaseTypedReplacement {
        lease_token: LeaseToken,
    },
    ReleaseLease {
        lease_token: LeaseToken,
    },
    ShowInlineNotice {
        text: String,
    },
}

/// Standard OSC 7501 Program Status Protocol states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OscStatus {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

/// Trace record emitted by `vapor-core` / `vapor-sim` for TLA+ trace validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEvent {
    pub step: u64,
    pub phase_before: RotationPhase,
    pub phase_after: RotationPhase,
    pub swap_epoch: SwapEpoch,
    pub active_lease: Option<LeaseToken>,
    pub pending_lease: Option<LeaseToken>,
    pub queued_count: usize,
    pub input: RotationInput,
}

/// Abstract pool transport implemented by HTTP/UDS client and by `SimNet` in DST.
pub trait PoolTransport: Send + Sync {
    fn acquire_lease(&self, req: AcquireLeaseRequest) -> Result<Option<Lease>, String>;
    fn renew_lease(&self, token: LeaseToken, ttl_secs: u64) -> Result<bool, String>;
    fn release_lease(&self, token: LeaseToken) -> Result<(), String>;
    fn list_accounts(&self) -> Result<Vec<AccountRecord>, String>;
    fn trail_binding(&self, _token: LeaseToken) -> Option<vapor_proto::TrailLeaseBinding> {
        None
    }
}

/// Spawn specification produced by a `ProviderAdapter`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnSpec {
    pub program: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: String,
    pub initial_prompt_via_queue: bool,
}

/// Provider-specific adapter contract (Claude Code, Codex, Antigravity).
pub trait ProviderAdapter: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn supports_images(&self) -> bool;
    fn build_spawn_spec(
        &self,
        account: &AccountRecord,
        cwd: &str,
        model: Option<&str>,
        extra_args: &[String],
    ) -> Result<SpawnSpec, String>;
    fn build_handoff(
        &self,
        session_id: &SessionId,
        cwd: &str,
        source_account: &AccountRecord,
        target_account: &AccountRecord,
        screen_tail: &str,
        handoff_dir: &std::path::Path,
    ) -> Result<HandoffBundle, String>;
}

/// Policy knobs for routing and fallback decisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingPolicy {
    pub allow_model_fallback: bool,
    pub allow_cross_provider: bool,
    pub frontier_sessions_per_account: u32,
    pub preferred_host: Option<HostId>,
}

impl Default for RoutingPolicy {
    fn default() -> Self {
        Self {
            allow_model_fallback: true,
            allow_cross_provider: true,
            frontier_sessions_per_account: 2,
            preferred_host: None,
        }
    }
}

/// Outcome of routing on limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum LimitDecision {
    RedeemEarnedReset {
        account_id: AccountId,
    },
    SwitchAccount {
        account_id: AccountId,
        provider: ProviderKind,
        tier: ModelTier,
    },
    Wait {
        reason: String,
    },
}
