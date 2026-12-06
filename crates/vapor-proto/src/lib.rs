//! Canonical wire and domain types shared across Vapor crates (`vapor-core`,
//! `vapor-providers`, `vapord`, `vapor`, and `vapor-sim`).

pub mod surface;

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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facets: BTreeMap<String, serde_json::Value>,
    pub id: AccountId,
    pub label: String,
    pub provider: ProviderKind,
    /// Originating host in a paired multi-host pool. Local-only snapshots omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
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

/// Redacted subscription identity observed for a local active lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrailLeaseBinding {
    pub daemon_host: HostId,
    pub profile_key: String,
    pub account: String,
    pub provider: ProviderKind,
    pub session_id: SessionId,
    pub acquired_at: u64,
    pub observed_at: u64,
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

/// Push events streamed over `vapord`'s WebSocket endpoint (`/v1/events`)
/// and dispatched to subscribed lifecycle plugins.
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
    UsageObserved {
        account_id: AccountId,
        provider: ProviderKind,
        usage: UsageSnapshot,
    },
    SessionStarted {
        session_id: SessionId,
        account_id: AccountId,
        provider: ProviderKind,
        cwd: String,
        started_at_secs: u64,
    },
    SessionEnded {
        session_id: SessionId,
        account_id: AccountId,
        provider: ProviderKind,
        cwd: String,
        exit_code: i32,
        transcript_path: Option<String>,
        duration_secs: u64,
    },
    LimitHit {
        session_id: SessionId,
        account_id: AccountId,
        provider: ProviderKind,
        reason: String,
    },
    HandoffCommitted(HandoffReceipt),
    ResetEligible {
        account_id: AccountId,
        provider: ProviderKind,
        claim_url: Option<String>,
    },
    TaskUpdated(TaskRecord),
    TaskRemoved {
        task_id: String,
    },
    /// Live activity of a wrapped session, reported by the `vapor` wrapper as it changes.
    /// `attention` is present exactly when the session is waiting on a person.
    SessionStatus {
        session_id: SessionId,
        activity: SessionActivity,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attention: Option<TaskAttention>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The window title the wrapped client last set for its terminal, with any leading
    /// status glyph removed. Reported by the `vapor` wrapper when it changes; the daemon
    /// uses it to name the session's task.
    SessionTitle {
        session_id: SessionId,
        title: String,
    },
}

impl PoolEvent {
    /// Returns `true` for events a wrapper reports to its own daemon as input. The daemon
    /// folds them into state (a `SessionStatus` becomes a `TaskUpdated`) and never forwards
    /// the raw event to WebSocket subscribers, plugins, or the cloud relay.
    #[must_use]
    pub const fn is_host_local(&self) -> bool {
        matches!(self, Self::SessionStatus { .. } | Self::SessionTitle { .. })
    }

    /// Returns the canonical snake_case event name used by plugin manifests (`events = [...]`).
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::Snapshot(_) => "snapshot",
            Self::LeaseAcquired(_) => "lease_acquired",
            Self::LeaseReleased { .. } => "lease_released",
            Self::AccountUpdated(_) => "account_updated",
            Self::UsageObserved { .. } => "usage_observed",
            Self::SessionStarted { .. } => "session_started",
            Self::SessionEnded { .. } => "session_ended",
            Self::LimitHit { .. } => "limit_hit",
            Self::HandoffCommitted(_) => "handoff_committed",
            Self::ResetEligible { .. } => "reset_eligible",
            Self::TaskUpdated(_) => "task_updated",
            Self::TaskRemoved { .. } => "task_removed",
            Self::SessionStatus { .. } => "session_status",
            Self::SessionTitle { .. } => "session_title",
        }
    }
}

/// Lifecycle state of a dispatched Rex task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Launching,
    Working,
    Waiting,
    Idle,
    Exited,
    Failed,
}

/// Why a session is waiting on a person ("Needs you").
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    /// A tool, command, or folder-trust approval is pending.
    Permission,
    /// The agent asked a question or is waiting for a plan decision.
    Question,
    /// Sign-in or re-authentication is required.
    Auth,
    /// Every eligible account is out of usage, so the session cannot continue on its own.
    Limit,
    /// The session hit an error it could not recover from by itself.
    Error,
}

/// The reason a task needs a person, with a short human-readable message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAttention {
    pub kind: AttentionKind,
    pub message: String,
    pub since_secs: u64,
}

/// Coarse live activity of a wrapped session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivity {
    /// The agent is running a turn.
    Working,
    /// The agent finished its turn and is ready for the next prompt.
    Idle,
    /// The session is stopped until a person acts.
    NeedsYou,
}

/// How a task came to be tracked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOrigin {
    /// Created by `POST /v1/dispatch`; `vapord` opened the terminal for it.
    #[default]
    Dispatch,
    /// A person ran `vapor <provider>` in their own terminal and the wrapper registered it.
    /// Such a task lives exactly as long as its session.
    Terminal,
}

impl TaskOrigin {
    /// Returns `true` for the default origin, which is omitted from the wire.
    #[must_use]
    pub fn is_dispatch(&self) -> bool {
        matches!(self, Self::Dispatch)
    }
}

/// Task tracked by `vapord`: a dispatched prompt, or a session a person started themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub prompt: String,
    pub title: String,
    pub provider: ProviderKind,
    pub cwd: String,
    pub project: String,
    pub rex_session: String,
    pub rex_window: Option<String>,
    pub rex_block: Option<String>,
    pub account_id: Option<AccountId>,
    pub session_id: Option<SessionId>,
    pub pid: Option<u32>,
    pub state: TaskState,
    pub headline: String,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<ModelTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Set while the task is waiting on a person; absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention: Option<TaskAttention>,
    #[serde(default, skip_serializing_if = "TaskOrigin::is_dispatch")]
    pub origin: TaskOrigin,
    /// A person chose `title`: automatic renaming leaves it alone until it is unpinned.
    #[serde(default, skip_serializing_if = "is_false")]
    pub title_pinned: bool,
    /// Open extension facets bag (`namespace -> json`), omitted on the wire when empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facets: BTreeMap<String, serde_json::Value>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Request payload for `POST /v1/tasks/{id}/rename`. A title pins that name; `null` (or an
/// empty one) unpins it and returns the task to its automatic name.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RenameTaskRequest {
    #[serde(default)]
    pub title: Option<String>,
}

/// Request payload for `POST /v1/dispatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRequest {
    pub prompt: String,
    #[serde(default)]
    pub project: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
}

/// Response payload for `POST /v1/dispatch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchResponse {
    pub task: TaskRecord,
}

/// Request payload for `POST /v1/sessions/adopt`: registers a session a person started in
/// their own terminal so its status ("Needs you", working, ready) is tracked like a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptSessionRequest {
    /// The wrapper's process id. Only meaningful on the machine named by `host_id`.
    pub pid: u32,
    /// The installation the wrapper runs on. A daemon watches the process only when this
    /// is its own installation; without it, or for another machine, the pid says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
    pub session_id: SessionId,
    pub account_id: AccountId,
    pub provider: ProviderKind,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rex_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rex_block: Option<String>,
}

/// Request payload for `POST /v1/tasks/{id}/attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachTaskRequest {
    /// The wrapper's process id. Only meaningful on the machine named by `host_id`.
    pub pid: u32,
    /// The installation the wrapper runs on; see [`AdoptSessionRequest::host_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
    pub session_id: SessionId,
    pub account_id: AccountId,
    #[serde(default)]
    pub rex_block: Option<String>,
}

/// Response payload for `POST /v1/tasks/{id}/focus`.
///
/// The daemon makes the task's tab the active one of its Rex session and focuses its block.
/// Bringing the Rex app forward on that session is the caller's part whenever
/// `needs_app_activate` is set (the daemon can only ask the app itself when Rex's Remote
/// Control setting is on): `tell application "Rex" to show (first session whose id ends with
/// "<rex_session>")`, or `show "<rex_session_label>"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FocusTaskResponse {
    /// The task's block took the focus inside its session.
    pub focused_block: bool,
    /// The Rex app was not switched to the session: the caller still has to.
    pub needs_app_activate: bool,
    /// The Rex session id as Rex has it now (empty when the session could not be found).
    pub rex_session: String,
    pub rex_window: Option<String>,
    pub rex_block: Option<String>,
    /// The session's label in Rex, when the session was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rex_session_label: Option<String>,
}

/// Response payload for `DELETE /v1/tasks/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DismissTaskResponse {
    pub dismissed: bool,
}

/// Known project directory discovered under `~/src` or active Rex sessions (`GET /v1/projects`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    /// Opaque key for synchronized project facets across workspace reads.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub facet_id: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facets: BTreeMap<String, serde_json::Value>,
    pub name: String,
    pub path: String,
    pub active_rex_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<HostId>,
    /// For a linked git worktree, the name of the repository it belongs to, so clients can
    /// group the many short-lived checkouts of one repository under it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_of: Option<String>,
}

/// Summary of a host participating in a multi-host Vapor pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    pub host_id: HostId,
    pub name: String,
    pub online: bool,
    pub last_seen_secs: u64,
    pub project_count: u32,
    pub active_tasks: u32,
}

/// Outcome of a native or plugin-backed earned-reset claim attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimResetStatus {
    /// Quota recovery was directly confirmed by the provider (e.g., Codex RPC).
    Restored,
    /// A claim action was submitted (e.g., by an external plugin); `vapord` will
    /// re-probe natively to verify quota recovery before marking the account Ready.
    Submitted,
    /// No reset was claimed (e.g., not offered, session needs sign-in, or transient issue).
    NotClaimed,
    /// Provider explicitly reported no earned-reset credit/offer available.
    NotOffered,
    /// No native claimer or capability plugin is configured for this provider.
    Unavailable,
}

/// Response returned by `POST /v1/accounts/{id}/claim-reset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimResetResponse {
    pub account_id: AccountId,
    pub provider: ProviderKind,
    pub status: ClaimResetStatus,
    pub reason: Option<String>,
    pub claim_url: Option<String>,
    /// Name of the handler that served the request (e.g., `"native:codex"` or `"plugin:claude-reset"`).
    pub source: String,
}

/// Stdin JSON payload sent by `vapord` to a capability plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PluginActionRequest {
    ClaimReset {
        idempotency_key: String,
        account: AccountRecord,
        claim_url: Option<String>,
    },
}

/// Stdout JSON payload returned by a capability plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginActionResponse {
    pub status: ClaimResetStatus,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub claim_url: Option<String>,
}

/// Public summary of a discovered plugin returned by `GET /v1/plugins`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInfo {
    pub name: String,
    pub mode: String,
    pub events: Vec<String>,
    pub capabilities: Vec<String>,
    pub command: Vec<String>,
    pub manifest_path: String,
    pub enabled: bool,
    /// Ships inside the daemon rather than living in the plugins folder. A built-in steps
    /// aside (`enabled` is false) while a plugin from the folder declares its capability.
    #[serde(default, skip_serializing_if = "is_false")]
    pub builtin: bool,
    /// Why the plugin's most recent run failed; absent after a run that succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// When the plugin last ran, in seconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_secs: Option<u64>,
}

/// Request payload for `POST /v1/events/emit` (used by `vapor` CLI to publish
/// session lifecycle events like `session_started`, `session_ended`, and `limit_hit`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmitEventRequest {
    pub event: PoolEvent,
}

/// Response payload for `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub version: String,
}

/// How Sync local discovered an account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportSource {
    Local,
    VaporProfile,
    Managed,
}

/// Outcome of one discovery candidate, including candidates with no routable login.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportStatus {
    Imported,
    Existing,
    Unavailable,
    Alias,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportInventoryRow {
    pub provider: ProviderKind,
    pub account_id: Option<AccountId>,
    pub source: ImportSource,
    pub status: ImportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Response payload for `POST /v1/accounts/import`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportAccountsResponse {
    pub imported: Vec<AccountRecord>,
    pub skipped: Vec<AccountId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inventory: Vec<ImportInventoryRow>,
}

/// Request payload for `POST /v1/accounts/{id}/hold`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HoldAccountRequest {
    #[serde(default)]
    pub reason: Option<String>,
}

/// Response payload for `DELETE /v1/accounts/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveAccountResponse {
    pub removed: bool,
    pub revoked_leases: u32,
}

/// Error payload returned with `409 Conflict` from `DELETE /v1/accounts/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoveAccountConflict {
    pub error: String,
    pub active_sessions: u32,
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

/// A discoverable page from an active, locally granted workspace plugin.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspacePage {
    pub id: String,
    pub title: String,
    pub plugin_id: String,
}

/// True when a page identifier is one portable HTTP path component on all clients.
pub fn valid_workspace_page_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Structured output accepted from a `name_task` capability plugin or embedded TS plugin.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NameTaskOutput {
    /// Requests a local text model title when the invoking device grants llm.local.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_local_title: bool,
    /// Requests a stored 128px icon from the device's image.icon provider.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub use_local_icon: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facets: BTreeMap<String, serde_json::Value>,
}

/// Responsive layout breakpoint shared across `Vapor.app`, `VaporIOS`, and `vapor-tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewportClass {
    Compact,
    Regular,
}

impl ViewportClass {
    /// Classifies logical point width (`< 620pt` -> `Compact`, `>= 620pt` -> `Regular`).
    #[must_use]
    pub fn from_width_pt(width_pt: f32) -> Self {
        if width_pt < f32::from(surface::REGULAR_MIN_POINTS) {
            Self::Compact
        } else {
            Self::Regular
        }
    }

    /// Classifies terminal column width (`< 100 cols` -> `Compact`, `>= 100 cols` -> `Regular`).
    #[must_use]
    pub const fn from_terminal_cols(cols: u16) -> Self {
        if cols < surface::REGULAR_MIN_COLUMNS {
            Self::Compact
        } else {
            Self::Regular
        }
    }
}

/// Canonical Obsidian Swiss-Grid design tokens shared across Mac, iOS, and TUI surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeTokens {
    pub panel_hex: String,
    pub footer_hex: String,
    pub field_hex: String,
    pub menu_hex: String,
    pub paper_white_hex: String,
    pub muted_ink_hex: String,
    pub hairline_hex: String,
    pub accent_hex: String,
    pub provider_hexes: [String; 6],
}

impl ThemeTokens {
    /// Returns the canonical Obsidian Swiss-Grid palette.
    #[must_use]
    pub fn obsidian_swiss_grid() -> Self {
        Self {
            panel_hex: surface::PANEL.hex.into(),
            footer_hex: surface::FOOTER.hex.into(),
            field_hex: surface::FIELD.hex.into(),
            menu_hex: surface::MENU.hex.into(),
            paper_white_hex: surface::PAPER.hex.into(),
            muted_ink_hex: surface::MUTED.hex.into(),
            hairline_hex: surface::HAIRLINE.hex.into(),
            accent_hex: surface::ACCENT.hex.into(),
            provider_hexes: [
                surface::CLAUDE,
                surface::CODEX,
                surface::ANTIGRAVITY,
                surface::PROVIDER_4,
                surface::PROVIDER_5,
                surface::PROVIDER_6,
            ]
            .map(|color| color.hex.into()),
        }
    }
}

impl Default for ThemeTokens {
    fn default() -> Self {
        Self::obsidian_swiss_grid()
    }
}

/// Named semantic UI slot exposed by Vapor surfaces for plugin advice lenses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UiSlotId(pub String);

impl UiSlotId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Advice composition mode for a UI slot lens (`:before`, `:after`, `:around`, `:replace`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotAdviceMode {
    Before,
    After,
    Around,
    Replace,
}

/// Layout axis for [`ViewNode::Stack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StackAxis {
    Horizontal,
    Vertical,
}

/// Deterministic 2D vector draw command inside [`ViewNode::Canvas2D`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DrawCmd {
    Clear {
        color_hex: String,
    },
    FillRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        #[serde(default)]
        radius: f32,
        color_hex: String,
    },
    StrokeRect {
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        #[serde(default)]
        radius: f32,
        width: f32,
        color_hex: String,
    },
    Circle {
        cx: f32,
        cy: f32,
        r: f32,
        color_hex: String,
    },
    Line {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        width: f32,
        color_hex: String,
    },
}

/// Row item inside a [`ViewSection`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewListItem {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_hex: Option<String>,
}

/// Section inside [`ViewNode::SectionList`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ViewSection {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
    #[serde(default)]
    pub items: Vec<ViewListItem>,
}

/// Post node inside [`ViewNode::ThreadView`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThreadPostNode {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created_at_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<String>,
}

/// Declarative cross-surface presentation node returned by UI slot lenses and plugin pages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ViewNode {
    DefaultSlot,
    IconTile {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon_sha256: Option<String>,
        fallback_glyph: String,
        accent_hex: String,
        #[serde(default = "default_icon_tile_size")]
        size_pt: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        child: Option<Box<ViewNode>>,
    },
    BadgePill {
        label: String,
        accent_hex: String,
    },
    Stack {
        axis: StackAxis,
        #[serde(default)]
        gap_pt: u16,
        children: Vec<ViewNode>,
    },
    SectionList {
        sections: Vec<ViewSection>,
    },
    ThreadView {
        thread_id: String,
        title: String,
        status: String,
        posts: Vec<ThreadPostNode>,
    },
    KeyValueCard {
        title: String,
        rows: Vec<(String, String)>,
    },
    StatusBanner {
        tone: String,
        message: String,
    },
    ActionButton {
        id: String,
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shortcut: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accent_hex: Option<String>,
    },
    IsolatedWebSurface {
        #[serde(default)]
        plugin_id: String,
        title: String,
        html: String,
        height_pt: u16,
    },
    Canvas2D {
        width: u32,
        height: u32,
        commands: Vec<DrawCmd>,
    },
}

fn default_icon_tile_size() -> u16 {
    18
}

/// Fixed-width lexicographic Hybrid Logical Clock stamp: `<ms:13><counter:4>-<device:16hex>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct HlcStamp(pub String);

impl HlcStamp {
    /// Formats a canonical 34-character HLC stamp (`<ms:013><counter:04>-<device:16hex>`).
    #[must_use]
    pub fn format(wall_ms: u64, counter: u16, device_id_hex16: &str) -> Self {
        let clamped_ms = wall_ms.min(9_999_999_999_999);
        let clamped_counter = counter.min(9_999);
        let mut dev = String::with_capacity(16);
        for b in device_id_hex16.bytes() {
            if dev.len() == 16 {
                break;
            }
            if b.is_ascii_hexdigit() {
                dev.push((b as char).to_ascii_lowercase());
            }
        }
        while dev.len() < 16 {
            dev.push('0');
        }
        Self(format!("{clamped_ms:013}{clamped_counter:04}-{dev}"))
    }

    /// Parses `(wall_ms, counter, device_hex16)` from a canonical HLC stamp.
    pub fn parse_parts(&self) -> Option<(u64, u16, &str)> {
        let raw = self.0.as_str();
        if raw.len() != 34
            || !raw.as_bytes()[..17].iter().all(u8::is_ascii_digit)
            || raw.as_bytes()[17] != b'-'
        {
            return None;
        }
        let ms = raw[0..13].parse::<u64>().ok()?;
        let counter = raw[13..17].parse::<u16>().ok()?;
        let dev = &raw[18..34];
        if !dev.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        Some((ms, counter, dev))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Deduplicated outbound mutation queued in `_vapor_outbox` and pushed to `/api/relay/v1/sync/push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncOp {
    pub local_seq: i64,
    pub namespace: String,
    #[serde(alias = "table_name", alias = "tableName")]
    pub table: String,
    pub pk: String,
    pub op: String,
    pub hlc: HlcStamp,
    #[serde(default)]
    pub fence: i64,
    #[serde(default)]
    pub changed_cols: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub envelope: serde_json::Value,
}

/// Per-account D1 + R2 + monthly write-op quota accounting returned by Cloud Relay sync.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserSyncQuota {
    pub d1_bytes: u64,
    pub d1_max_bytes: u64,
    pub r2_bytes: u64,
    pub r2_max_bytes: u64,
    pub monthly_write_ops: u64,
    pub max_monthly_write_ops: u64,
}

/// Request payload for `POST /api/relay/v1/sync/push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPushRequest {
    pub device_id: String,
    #[serde(default)]
    pub watermark_seq: i64,
    pub ops: Vec<SyncOp>,
}

/// Response payload for `POST /api/relay/v1/sync/push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPushResponse {
    pub accepted: usize,
    pub server_seq: i64,
    #[serde(default)]
    pub rejected_quota: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<UserSyncQuota>,
}

/// Sequenced change record returned by `GET /api/relay/v1/sync/pull` or `sync_delta` WS frames.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncChange {
    pub server_seq: i64,
    pub namespace: String,
    #[serde(alias = "table_name", alias = "tableName")]
    pub table: String,
    pub pk: String,
    pub op: String,
    pub hlc: HlcStamp,
    #[serde(default)]
    pub fence: i64,
    #[serde(default)]
    pub changed_cols: Vec<String>,
    #[serde(default)]
    pub col_hlcs: BTreeMap<String, HlcStamp>,
    #[serde(default)]
    pub envelope: serde_json::Value,
    #[serde(
        default,
        alias = "originDeviceId",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_id: Option<String>,
}

/// Response payload for `GET /api/relay/v1/sync/pull`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncPullResponse {
    pub changes: Vec<SyncChange>,
    pub head_seq: i64,
    #[serde(default)]
    pub watermark_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<UserSyncQuota>,
}

/// Request payload for `POST /v1/ml/transcribe` (Parakeet ANE / fallback).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MlTranscribeRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_base64: Option<String>,
    #[serde(default)]
    pub sample_rate_hz: u32,
    #[serde(default)]
    pub rolling_tail: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_hint: Option<String>,
}

/// Response payload for `POST /v1/ml/transcribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlTranscribeResponse {
    pub text: String,
    pub is_final: bool,
    pub model_id: String,
    pub latency_ms: u64,
}

/// Request payload for `POST /v1/ml/embed` (`EmbeddingGemma 2` 256d `int8` + 256-bit binary).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MlEmbedRequest {
    pub texts: Vec<String>,
}

/// Response payload for `POST /v1/ml/embed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlEmbedResponse {
    pub model_id: String,
    pub vectors_int8_base64: Vec<String>,
    pub vectors_bits_hex: Vec<String>,
}

/// Request payload for `POST /v1/ml/decide` (`Cerebellum-2B` / `clef-flash` single-pass scorer).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MlDecideRequest {
    pub prompt: String,
    pub candidates: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_tag: Option<String>,
}

/// Response payload for `POST /v1/ml/decide`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MlDecideResponse {
    pub winner: String,
    pub scores: BTreeMap<String, f64>,
    pub model_id: String,
    pub latency_ms: u64,
}

/// Request payload for `POST /v1/ml/complete` (`Gemma 4` / `Inkling 2 Mini`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MlCompleteRequest {
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

/// Response payload for `POST /v1/ml/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlCompleteResponse {
    pub text: String,
    pub model_id: String,
    pub latency_ms: u64,
}

/// Request payload for `POST /v1/ml/icon` (`Bonsai Image 4B` / deterministic procedural `128×128` PNG).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MlIconRequest {
    pub seed_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_px: Option<u32>,
}

/// Response payload for `POST /v1/ml/icon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlIconResponse {
    pub sha256: String,
    pub png_base64: String,
    pub accent_hex: String,
    pub fallback_glyph: String,
    pub model_id: String,
}

/// Capability permission scopes declared by a `.vpkg` or local Vapor plugin.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PluginPermissions {
    #[serde(default)]
    pub storage: bool,
    #[serde(default)]
    pub facets_read: Vec<String>,
    #[serde(default)]
    pub facets_write: Vec<String>,
    #[serde(default)]
    pub ml: Vec<String>,
    #[serde(default)]
    pub network: Vec<String>,
    #[serde(default)]
    pub ui_slots: Vec<String>,
}

/// First-party `@vapor/forum` thread record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumThread {
    pub id: String,
    pub project: String,
    pub title: String,
    pub status: String,
    pub created_by: String,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

/// First-party `@vapor/forum` post record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumPost {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facets: BTreeMap<String, serde_json::Value>,
    pub id: String,
    pub thread_id: String,
    pub project: String,
    pub author: String,
    pub body: String,
    pub created_at_secs: u64,
}

/// First-party `@vapor/forum` fenced task claim record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumTask {
    pub id: String,
    pub project: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee: Option<String>,
    pub fence: i64,
    #[serde(default)]
    pub advisory_paths: Vec<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub updated_at_secs: u64,
}

/// Target audience of a `@vapor/forum` question (`agent` peer vs `owner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForumQuestionAudience {
    Agent,
    Owner,
}

/// First-party `@vapor/forum` question record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumQuestion {
    pub id: String,
    pub project: String,
    pub audience: ForumQuestionAudience,
    pub author: String,
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub promoted_decision_id: Option<String>,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

/// Lifecycle status of a `@vapor/forum` architectural decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForumDecisionStatus {
    Proposed,
    Kept,
    Retired,
}

/// First-party `@vapor/forum` architectural decision record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumDecision {
    pub id: String,
    pub project: String,
    pub title: String,
    pub summary: String,
    pub status: ForumDecisionStatus,
    pub author: String,
    pub created_at_secs: u64,
    pub updated_at_secs: u64,
}

/// Snapshot of a project's Forum state for UI surfaces and `prime(project, max_tokens)`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ForumSnapshot {
    pub project: String,
    pub threads: Vec<ForumThread>,
    pub posts: Vec<ForumPost>,
    pub tasks: Vec<ForumTask>,
    pub questions: Vec<ForumQuestion>,
    pub decisions: Vec<ForumDecision>,
    pub unanswered_owner_questions: usize,
}

/// Compact context payload built by `prime(project, max_tokens)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumPrimeContext {
    pub project: String,
    pub max_tokens: usize,
    pub estimated_tokens: usize,
    pub markdown: String,
    pub kept_decisions: usize,
    pub open_owner_questions: usize,
    pub active_tasks: usize,
}

/// Hybrid search hit returned by `vapor-store` two-pass Hamming/`int8` + FTS5 RRF search.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridSearchHit {
    pub doc_id: String,
    pub kind: String,
    pub project: String,
    pub title: String,
    pub snippet: String,
    pub rrf_score: f64,
    pub kept_decision_boosted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct GoldenFixturesV1 {
        health_response: HealthResponse,
        pool_snapshot: PoolSnapshot,
        claim_reset_response: ClaimResetResponse,
        import_accounts_response: ImportAccountsResponse,
        task_record: TaskRecord,
        dispatch_response: DispatchResponse,
        focus_task_response: FocusTaskResponse,
        project_info: ProjectInfo,
        pool_events: BTreeMap<String, PoolEvent>,
        renamed_task_record: TaskRecord,
        rename_task_request: RenameTaskRequest,
        unpin_task_request: RenameTaskRequest,
        plugin_infos: Vec<PluginInfo>,
    }

    fn build_golden_fixtures_v1() -> GoldenFixturesV1 {
        let ready_usage = UsageSnapshot {
            observed_at_secs: 1_765_000_100,
            five_hour: Some(QuotaWindow {
                used: BasisPoints(3_250),
                resets_at_secs: Some(1_765_014_400),
                window_secs: 18_000,
            }),
            weekly: Some(QuotaWindow {
                used: BasisPoints(5_400),
                resets_at_secs: Some(1_765_500_000),
                window_secs: 604_800,
            }),
            groups: vec![QuotaGroup {
                name: "claude-opus".to_string(),
                models: vec![
                    "claude-opus-4-6".to_string(),
                    "claude-sonnet-4-6".to_string(),
                ],
                five_hour: Some(QuotaWindow {
                    used: BasisPoints(2_500),
                    resets_at_secs: Some(1_765_014_400),
                    window_secs: 18_000,
                }),
                weekly: Some(QuotaWindow {
                    used: BasisPoints(4_000),
                    resets_at_secs: Some(1_765_500_000),
                    window_secs: 604_800,
                }),
            }],
            earned_reset_available: true,
        };

        let ready_account = AccountRecord {
            facets: Default::default(),
            id: AccountId("claude:work".to_string()),
            label: "work@example.com".to_string(),
            provider: ProviderKind::Claude,
            host_id: None,
            pinned_host: None,
            config_dir: Some("/Users/dev/.config/vapor/profiles/claude/work".to_string()),
            readiness: AccountReadiness::Ready,
            usage: Some(ready_usage.clone()),
            active_sessions: 1,
            active_frontier_sessions: 1,
            supports_images: true,
        };

        let limited_account = AccountRecord {
            facets: Default::default(),
            id: AccountId("codex:team".to_string()),
            label: "team@example.com".to_string(),
            provider: ProviderKind::Codex,
            host_id: None,
            pinned_host: None,
            config_dir: Some("/Users/dev/.codex".to_string()),
            readiness: AccountReadiness::Limited {
                resets_at_secs: Some(1_765_010_000),
                reason: "5h rate limit reached".to_string(),
            },
            usage: Some(UsageSnapshot {
                observed_at_secs: 1_765_000_050,
                five_hour: Some(QuotaWindow {
                    used: BasisPoints::FULL,
                    resets_at_secs: Some(1_765_010_000),
                    window_secs: 18_000,
                }),
                weekly: None,
                groups: vec![],
                earned_reset_available: false,
            }),
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        };

        let held_account = AccountRecord {
            facets: Default::default(),
            id: AccountId("claude:personal".to_string()),
            label: "personal@example.com".to_string(),
            provider: ProviderKind::Claude,
            host_id: None,
            pinned_host: None,
            config_dir: Some("/Users/dev/.claude".to_string()),
            readiness: AccountReadiness::Held {
                reason: "held by operator".to_string(),
            },
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: true,
        };

        let signed_out_account = AccountRecord {
            facets: Default::default(),
            id: AccountId("antigravity:local".to_string()),
            label: "Antigravity (local)".to_string(),
            provider: ProviderKind::Antigravity,
            host_id: None,
            pinned_host: Some(HostId("macbook-pro".to_string())),
            config_dir: Some("/Users/dev/.gemini/antigravity-cli".to_string()),
            readiness: AccountReadiness::SignedOut,
            usage: None,
            active_sessions: 0,
            active_frontier_sessions: 0,
            supports_images: false,
        };

        let lease = Lease {
            token: LeaseToken(7),
            session_id: SessionId("sess-01".to_string()),
            host_id: HostId("macbook-pro".to_string()),
            account_id: AccountId("claude:work".to_string()),
            provider: ProviderKind::Claude,
            tier: ModelTier::Frontier,
            acquired_at_secs: 1_765_000_000,
            expires_at_secs: 1_765_000_300,
        };

        let mut metadata = BTreeMap::new();
        metadata.insert("daemon".to_string(), "vapord".to_string());

        let pool_snapshot = PoolSnapshot {
            generated_at_secs: 1_765_000_120,
            accounts: vec![
                ready_account.clone(),
                limited_account.clone(),
                held_account.clone(),
                signed_out_account.clone(),
            ],
            leases: vec![lease.clone()],
            metadata,
        };

        let claim_reset_response = ClaimResetResponse {
            account_id: AccountId("codex:team".to_string()),
            provider: ProviderKind::Codex,
            status: ClaimResetStatus::Restored,
            reason: Some("redeemed earned reset credit".to_string()),
            claim_url: None,
            source: "native:codex".to_string(),
        };

        let import_accounts_response = ImportAccountsResponse {
            imported: vec![ready_account.clone()],
            skipped: vec![AccountId("claude:personal".to_string())],
            inventory: Vec::new(),
        };

        let task_record = TaskRecord {
            id: "task-01".to_string(),
            prompt: "@vapor fix ci lint failure in http router".to_string(),
            title: "fix-ci-lint".to_string(),
            provider: ProviderKind::Claude,
            cwd: "/Users/dev/src/vapor".to_string(),
            project: "vapor".to_string(),
            rex_session: "vapor".to_string(),
            rex_window: Some("ci".to_string()),
            rex_block: Some("blk-42".to_string()),
            account_id: Some(AccountId("claude:work".to_string())),
            session_id: Some(SessionId("sess-01".to_string())),
            pid: Some(4242),
            state: TaskState::Working,
            headline: "Running on claude:work".to_string(),
            created_at_secs: 1_765_000_000,
            updated_at_secs: 1_765_000_120,
            host_id: None,
            tier: None,
            model: None,
            attention: None,
            origin: TaskOrigin::Dispatch,
            title_pinned: false,
            facets: BTreeMap::new(),
        };

        let dispatch_response = DispatchResponse {
            task: task_record.clone(),
        };
        let task_record_for_rename = task_record.clone();

        let focus_task_response = FocusTaskResponse {
            focused_block: true,
            needs_app_activate: false,
            rex_session: "vapor".to_string(),
            rex_window: Some("ci".to_string()),
            rex_block: Some("blk-42".to_string()),
            rex_session_label: Some("vapor".to_string()),
        };

        let project_info = ProjectInfo {
            facets: Default::default(),
            facet_id: String::new(),
            name: "vapor".to_string(),
            path: "/Users/dev/src/vapor".to_string(),
            active_rex_session: true,
            host_id: None,
            worktree_of: None,
        };

        let events = [
            PoolEvent::Snapshot(pool_snapshot.clone()),
            PoolEvent::LeaseAcquired(lease.clone()),
            PoolEvent::LeaseReleased {
                token: LeaseToken(7),
                session_id: SessionId("sess-01".to_string()),
            },
            PoolEvent::AccountUpdated(held_account.clone()),
            PoolEvent::UsageObserved {
                account_id: AccountId("claude:work".to_string()),
                provider: ProviderKind::Claude,
                usage: ready_usage,
            },
            PoolEvent::SessionStarted {
                session_id: SessionId("sess-01".to_string()),
                account_id: AccountId("claude:work".to_string()),
                provider: ProviderKind::Claude,
                cwd: "/Users/dev/src/vapor".to_string(),
                started_at_secs: 1_765_000_000,
            },
            PoolEvent::SessionEnded {
                session_id: SessionId("sess-01".to_string()),
                account_id: AccountId("claude:work".to_string()),
                provider: ProviderKind::Claude,
                cwd: "/Users/dev/src/vapor".to_string(),
                exit_code: 0,
                transcript_path: Some(
                    "/Users/dev/.claude/projects/vapor/sess-01.jsonl".to_string(),
                ),
                duration_secs: 120,
            },
            PoolEvent::LimitHit {
                session_id: SessionId("sess-01".to_string()),
                account_id: AccountId("codex:team".to_string()),
                provider: ProviderKind::Codex,
                reason: "5h rate limit reached".to_string(),
            },
            PoolEvent::HandoffCommitted(HandoffReceipt {
                session_id: SessionId("sess-01".to_string()),
                swap_epoch: SwapEpoch(1),
                from_account: AccountId("codex:team".to_string()),
                to_account: AccountId("claude:work".to_string()),
                to_provider: ProviderKind::Claude,
                committed_at_secs: 1_765_000_115,
            }),
            PoolEvent::ResetEligible {
                account_id: AccountId("claude:work".to_string()),
                provider: ProviderKind::Claude,
                claim_url: Some("https://claude.ai/settings/usage".to_string()),
            },
            PoolEvent::TaskUpdated(task_record.clone()),
            PoolEvent::TaskRemoved {
                task_id: "task-01".to_string(),
            },
            PoolEvent::SessionStatus {
                session_id: SessionId("sess-01".to_string()),
                activity: SessionActivity::NeedsYou,
                attention: Some(TaskAttention {
                    kind: AttentionKind::Permission,
                    message: "Allow Bash: cargo test --workspace".to_string(),
                    since_secs: 1_765_000_118,
                }),
                detail: None,
            },
            PoolEvent::SessionTitle {
                session_id: SessionId("sess-01".to_string()),
                title: "Fix CI lint failure".to_string(),
            },
        ];

        let mut pool_events = BTreeMap::new();
        for ev in events {
            let key = ev.event_name().to_string();
            let prev = pool_events.insert(key, ev);
            assert!(prev.is_none(), "duplicate PoolEvent variant in fixture");
        }
        assert_eq!(
            pool_events.len(),
            14,
            "all 14 PoolEvent variants must be covered"
        );

        GoldenFixturesV1 {
            health_response: HealthResponse {
                status: "ok".to_string(),
                version: "0.1.0".to_string(),
            },
            pool_snapshot,
            claim_reset_response,
            import_accounts_response,
            task_record,
            dispatch_response,
            focus_task_response,
            project_info,
            pool_events,
            renamed_task_record: TaskRecord {
                title: "Router lint cleanup".to_string(),
                title_pinned: true,
                ..task_record_for_rename
            },
            rename_task_request: RenameTaskRequest {
                title: Some("Router lint cleanup".to_string()),
            },
            unpin_task_request: RenameTaskRequest { title: None },
            plugin_infos: vec![
                PluginInfo {
                    name: "builtin:session-namer".to_string(),
                    mode: "builtin".to_string(),
                    events: Vec::new(),
                    capabilities: vec!["name_task".to_string()],
                    command: Vec::new(),
                    manifest_path: String::new(),
                    enabled: true,
                    builtin: true,
                    last_error: None,
                    last_run_secs: None,
                },
                PluginInfo {
                    name: "notify".to_string(),
                    mode: "hook".to_string(),
                    events: vec!["task_lifecycle".to_string()],
                    capabilities: Vec::new(),
                    command: vec!["./notify.sh".to_string()],
                    manifest_path: "/Users/dev/.config/vapor/plugins/notify/plugin.toml"
                        .to_string(),
                    enabled: true,
                    builtin: false,
                    last_error: Some("plugin 'notify' exited with exit status: 1".to_string()),
                    last_run_secs: Some(1_765_000_130),
                },
            ],
        }
    }

    #[test]
    fn golden_json_fixtures_v1_match_byte_for_byte() {
        let fixtures = build_golden_fixtures_v1();
        let mut rendered =
            serde_json::to_string_pretty(&fixtures).expect("serialize golden fixtures");
        rendered.push('\n');

        let decoded: GoldenFixturesV1 =
            serde_json::from_str(&rendered).expect("round-trip golden fixtures");
        assert_eq!(decoded, fixtures);

        let fixture_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/v1.json");
        if std::env::var("UPDATE_FIXTURES").as_deref() == Ok("1") {
            if let Some(parent) = fixture_path.parent() {
                std::fs::create_dir_all(parent).expect("create fixtures dir");
            }
            std::fs::write(&fixture_path, &rendered).expect("write fixtures/v1.json");
            return;
        }

        let expected = std::fs::read_to_string(&fixture_path).unwrap_or_else(|err| {
            panic!(
                "failed to read {}: {err} (run `UPDATE_FIXTURES=1 cargo test -p vapor-proto` to generate)",
                fixture_path.display()
            )
        });
        assert_eq!(
            rendered,
            expected,
            "vapor-proto golden fixture drift detected in {}; run `UPDATE_FIXTURES=1 cargo test -p vapor-proto` if the schema change is intentional",
            fixture_path.display()
        );
    }

    #[test]
    fn host_summary_and_optional_host_id_round_trip_backward_compatible() {
        let summary = HostSummary {
            host_id: HostId("macbook-pro".to_string()),
            name: "MacBook Pro".to_string(),
            online: true,
            last_seen_secs: 1_765_000_500,
            project_count: 12,
            active_tasks: 3,
        };
        let encoded = serde_json::to_string(&summary).expect("serialize HostSummary");
        let decoded: HostSummary = serde_json::from_str(&encoded).expect("deserialize HostSummary");
        assert_eq!(decoded, summary);

        // Wire payloads without host_id deserialize to None, and None is omitted on serialization.
        let legacy_project = r#"{"name":"vapor","path":"/src/vapor","active_rex_session":false}"#;
        let project: ProjectInfo =
            serde_json::from_str(legacy_project).expect("deserialize legacy ProjectInfo");
        assert_eq!(project.host_id, None);
        let reencoded = serde_json::to_string(&project).expect("serialize ProjectInfo");
        assert!(!reencoded.contains("host_id"));

        let tagged_project = ProjectInfo {
            host_id: Some(HostId("mac-1".to_string())),
            ..project
        };
        let tagged_json = serde_json::to_string(&tagged_project).expect("serialize tagged project");
        assert!(tagged_json.contains(r#""host_id":"mac-1""#));

        let legacy_dispatch = r#"{"prompt":"fix lint"}"#;
        let dispatch: DispatchRequest =
            serde_json::from_str(legacy_dispatch).expect("deserialize legacy DispatchRequest");
        assert_eq!(dispatch.host_id, None);
        assert!(
            !serde_json::to_string(&dispatch)
                .unwrap()
                .contains("host_id")
        );

        let tagged_dispatch = DispatchRequest {
            host_id: Some(HostId("mac-2".to_string())),
            ..dispatch
        };
        let tagged_dispatch_json = serde_json::to_string(&tagged_dispatch).unwrap();
        let decoded_dispatch: DispatchRequest =
            serde_json::from_str(&tagged_dispatch_json).unwrap();
        assert_eq!(decoded_dispatch.host_id, Some(HostId("mac-2".to_string())));
    }

    #[test]
    fn sync_ui_ml_and_facets_wire_types_round_trip() {
        let mut task = build_golden_fixtures_v1().task_record;
        task.facets.insert(
            "session-art".to_string(),
            serde_json::json!({
                "icon_sha256": "0123456789abcdef",
                "fallback_glyph": "󰚩",
                "accent_hex": "#e85d2a"
            }),
        );
        let encoded_task = serde_json::to_string(&task).unwrap();
        assert!(encoded_task.contains(r#""facets":{"session-art":"#));
        let decoded_task: TaskRecord = serde_json::from_str(&encoded_task).unwrap();
        assert_eq!(decoded_task, task);

        assert_eq!(ViewportClass::from_width_pt(619.9), ViewportClass::Compact);
        assert_eq!(ViewportClass::from_width_pt(620.0), ViewportClass::Regular);
        assert_eq!(
            ViewportClass::from_terminal_cols(99),
            ViewportClass::Compact
        );
        assert_eq!(
            ViewportClass::from_terminal_cols(100),
            ViewportClass::Regular
        );

        let theme = ThemeTokens::obsidian_swiss_grid();
        assert_eq!(theme.panel_hex, "#141414");
        assert_eq!(theme.footer_hex, "#101010");
        assert_eq!(theme.accent_hex, "#e85d2a");

        let hlc = HlcStamp::format(1_765_000_120_000, 7, "0123456789abcdef");
        assert_eq!(hlc.as_str(), "17650001200000007-0123456789abcdef");
        assert_eq!(
            hlc.parse_parts(),
            Some((1_765_000_120_000, 7, "0123456789abcdef"))
        );

        let push = SyncPushRequest {
            device_id: "0123456789abcdef".to_string(),
            watermark_seq: 42,
            ops: vec![SyncOp {
                local_seq: 9,
                namespace: "core".to_string(),
                table: "core_tasks".to_string(),
                pk: "task-01".to_string(),
                op: "upsert".to_string(),
                hlc: hlc.clone(),
                fence: 3,
                changed_cols: BTreeMap::from([("title".into(), serde_json::json!("Router lint"))]),
                envelope: serde_json::json!({"title": "Router lint"}),
            }],
        };
        let push_json = serde_json::to_value(&push).unwrap();
        assert_eq!(push_json["deviceId"], "0123456789abcdef");
        assert_eq!(push_json["watermarkSeq"], 42);
        assert_eq!(push_json["ops"][0]["localSeq"], 9);
        assert_eq!(
            push_json["ops"][0]["changedCols"],
            serde_json::json!({"title":"Router lint"})
        );
        let decoded_push: SyncPushRequest = serde_json::from_value(push_json).unwrap();
        assert_eq!(decoded_push, push);

        let push_resp = SyncPushResponse {
            accepted: 1,
            server_seq: 108,
            rejected_quota: false,
            quota: None,
        };
        let push_resp_json = serde_json::to_value(&push_resp).unwrap();
        assert_eq!(push_resp_json["serverSeq"], 108);
        assert_eq!(push_resp_json["rejectedQuota"], false);

        let pull_resp = SyncPullResponse {
            changes: vec![SyncChange {
                server_seq: 108,
                namespace: "core".to_string(),
                table: "core_tasks".to_string(),
                pk: "task-01".to_string(),
                op: "upsert".to_string(),
                hlc,
                fence: 3,
                changed_cols: vec!["title".to_string()],
                col_hlcs: BTreeMap::new(),
                envelope: serde_json::json!({"title": "Router lint"}),
                device_id: Some("0123456789abcdef".to_string()),
            }],
            head_seq: 108,
            watermark_seq: 0,
            quota: None,
        };
        let pull_json = serde_json::to_value(&pull_resp).unwrap();
        assert_eq!(pull_json["changes"][0]["serverSeq"], 108);
        assert_eq!(pull_json["headSeq"], 108);
        let decoded_pull: SyncPullResponse = serde_json::from_value(pull_json).unwrap();
        assert_eq!(decoded_pull, pull_resp);

        let node = ViewNode::IconTile {
            icon_sha256: Some("abc".to_string()),
            fallback_glyph: "󰚩".to_string(),
            accent_hex: surface::ACCENT.hex.into(),
            size_pt: 18,
            child: Some(Box::new(ViewNode::DefaultSlot)),
        };
        let node_json = serde_json::to_string(&node).unwrap();
        let decoded_node: ViewNode = serde_json::from_str(&node_json).unwrap();
        assert_eq!(decoded_node, node);
    }
}
