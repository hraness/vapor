//! Canonical wire and domain types shared across Vapor crates (`vapor-core`,
//! `vapor-providers`, `vapord`, `vapor`, and `vapor-sim`).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Supported AI coding agent providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Claude,
    Codex,
    Antigravity,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
        }
    }
}

/// Unique identifier for an enrolled subscription account in the pool.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AccountId(pub String);

/// Unique identifier for a host/machine participating in the Rex mesh.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct HostId(pub String);

/// Unique identifier for a live Vapor-wrapped terminal session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

/// Monotonic fencing token issued by `vapord` for every lease acquisition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LeaseToken(pub u64);

/// Monotonic epoch incremented on every in-place child swap within a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SwapEpoch(pub u64);

/// Logical model tier used for fallback decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Frontier,
    Standard,
    Hydrogen,
}

/// Percentage usage in basis points (0..=10_000, where 10_000 = 100.00%) for exact integer math.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BasisPoints(pub u16);

impl BasisPoints {
    pub const ZERO: Self = Self(0);
    pub const FULL: Self = Self(10_000);
    pub const NINETY_PERCENT: Self = Self(9_000);
    pub const EIGHTY_PERCENT: Self = Self(8_000);

    pub fn from_percent(pct: u8) -> Self {
        Self((pct.min(100) as u16) * 100)
    }

    pub fn remaining(self) -> u16 {
        10_000u16.saturating_sub(self.0.min(10_000))
    }
}

/// Usage reading for a single rolling quota window (e.g., 5-hour or 7-day).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub used: BasisPoints,
    /// Unix epoch seconds when this window resets, if known.
    pub resets_at_secs: Option<u64>,
    /// Window length in seconds (e.g., 18_000 for 5h, 604_800 for 7d).
    pub window_secs: u64,
}

/// Named quota pool (used especially by Antigravity `agy usage --json` groups).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaGroup {
    pub name: String,
    pub models: Vec<String>,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
}

/// Point-in-time usage observation for an account.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub observed_at_secs: u64,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
    pub groups: Vec<QuotaGroup>,
    pub earned_reset_available: bool,
}

/// Current operational readiness of an account in the pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountReadiness {
    Ready,
    Limited {
        resets_at_secs: Option<u64>,
        reason: String,
    },
    Held {
        reason: String,
    },
    SignedOut,
}

/// Enrolled account metadata stored in `vapord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub id: AccountId,
    pub label: String,
    pub provider: ProviderKind,
    /// Optional host affinity (e.g., Antigravity single-login per host).
    pub pinned_host: Option<HostId>,
    /// Local profile/config directory (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`), if applicable.
    pub config_dir: Option<String>,
    pub readiness: AccountReadiness,
    pub usage: Option<UsageSnapshot>,
    pub active_sessions: u32,
    pub active_frontier_sessions: u32,
    pub supports_images: bool,
}

/// Active lease binding a session on a host to a pooled account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub token: LeaseToken,
    pub session_id: SessionId,
    pub host_id: HostId,
    pub account_id: AccountId,
    pub provider: ProviderKind,
    pub tier: ModelTier,
    pub acquired_at_secs: u64,
    pub expires_at_secs: u64,
}

/// Captured transcript watermark before staging a handoff (used for `NoStaleOriginalStop`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptWatermark {
    pub path: String,
    pub inode: u64,
    pub byte_len: u64,
}

/// A prompt queued by the user while a turn or rotation is in flight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
    pub has_images: bool,
    pub queued_at_secs: u64,
}

/// Portable handoff payload written to disk and referenced by the continuation prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffBundle {
    pub handoff_id: String,
    pub session_id: SessionId,
    pub cwd: String,
    pub source_provider: ProviderKind,
    pub source_account: AccountId,
    pub target_provider: ProviderKind,
    pub target_account: AccountId,
    pub active_prompt: Option<String>,
    pub recent_turns: Vec<PublicTurn>,
    pub redacted_screen_tail: String,
    pub staged_transcript_path: Option<String>,
    pub watermark: Option<TranscriptWatermark>,
    pub continuation_prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicTurn {
    pub role: String,
    pub text: String,
}

/// Durable receipt emitted once an in-place swap commits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffReceipt {
    pub session_id: SessionId,
    pub swap_epoch: SwapEpoch,
    pub from_account: AccountId,
    pub to_account: AccountId,
    pub to_provider: ProviderKind,
    pub committed_at_secs: u64,
}

/// Pool snapshot returned by `vapord` over HTTP/UDS or pushed over WebSocket.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PoolSnapshot {
    pub generated_at_secs: u64,
    pub accounts: Vec<AccountRecord>,
    pub leases: Vec<Lease>,
    pub metadata: BTreeMap<String, String>,
}

/// Push events streamed over `vapord`'s WebSocket endpoint (`/v1/events`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PoolEvent {
    Snapshot(PoolSnapshot),
    LeaseAcquired(Lease),
    LeaseReleased {
        token: LeaseToken,
        session_id: SessionId,
    },
    AccountUpdated(AccountRecord),
    HandoffCommitted(HandoffReceipt),
    ResetEligible {
        account_id: AccountId,
        provider: ProviderKind,
        claim_url: Option<String>,
    },
}

/// Request payload for acquiring a lease from `vapord`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcquireLeaseRequest {
    pub session_id: SessionId,
    pub host_id: HostId,
    pub provider: ProviderKind,
    pub tier: ModelTier,
    pub exclude_accounts: Vec<AccountId>,
    pub allow_model_fallback: bool,
    pub allow_cross_provider: bool,
    pub has_queued_images: bool,
    pub ttl_secs: u64,
}
