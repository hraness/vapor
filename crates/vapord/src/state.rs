//! Shared daemon state, atomic JSON persistence, lease reaper, and reset-hook dispatch.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, RwLock, broadcast};
use vapor_core::{
    DEFAULT_MAX_PANES_PER_WINDOW, NameSignals, PoolLedger, RemoveAccountError, RexSessionInfo,
    RouteOverride, RoutePlacement, RoutePlan, RoutingConfig, RoutingPolicy, apply_route_override,
    builtin_session_name, extract_at_project, make_pane_slug, resolve_dispatch_with_config,
    tidy_title,
};
use vapor_proto::{
    AccountId, AccountReadiness, AccountRecord, AcquireLeaseRequest, AdoptSessionRequest,
    AttachTaskRequest, ClaimResetResponse, ClaimResetStatus, DispatchRequest, DispatchResponse,
    FocusTaskResponse, HandoffReceipt, HostId, ImportAccountsResponse, Lease, LeaseToken,
    NameTaskOutput, PluginActionRequest, PluginInfo, PoolEvent, PoolSnapshot, ProjectInfo,
    ProviderKind, TaskOrigin, TaskRecord, TaskState,
};

use crate::plugins::{PluginRegistry, default_plugins_dir, parse_name_answer, task_env, wire_word};
use crate::rex_client::{BlockProcess, CliRexClient, RexClient, locate_focus_target};
use crate::tasks::TaskStore;
use vapor_store::VaporStore;

use crate::spawn_background;

/// Whether a process with this pid still exists. A pid we may not signal still exists.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    use nix::errno::Errno;
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    !matches!(kill(Pid::from_raw(raw), None), Err(Errno::ESRCH))
}

/// Without a way to ask, assume the process is alive: never settle a task on a guess.
#[cfg(not(unix))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// A process may have started this long after the task was last heard from and still be
/// the task's own (clock steps, coarse `ps` timing).
const PID_REUSE_SLACK_SECS: u64 = 120;

/// How long the process `pid` has been running, in seconds, or `None` when that cannot be
/// learned (no such process, no `ps`).
#[cfg(unix)]
fn process_age_secs(pid: u32) -> Option<u64> {
    let out = std::process::Command::new("ps")
        .args(["-o", "etime=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_elapsed(std::str::from_utf8(&out.stdout).ok()?)
}

#[cfg(not(unix))]
fn process_age_secs(_pid: u32) -> Option<u64> {
    None
}

/// Parses the elapsed time `ps` prints, `[[dd-]hh:]mm:ss`, into seconds.
fn parse_elapsed(text: &str) -> Option<u64> {
    let text = text.trim();
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let parts: Vec<u64> = clock
        .split(':')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<_>>()?;
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0, *minutes, *seconds),
        [hours, minutes, seconds] => (*hours, *minutes, *seconds),
        _ => return None,
    };
    if minutes > 59 || seconds > 59 {
        return None;
    }
    days.checked_mul(86_400)?
        .checked_add(hours.checked_mul(3600)?)?
        .checked_add(minutes * 60 + seconds)
}

/// Whether a process that has run for `age_secs` started after a task was last heard from,
/// which means it is not the wrapper that registered the task: that one was already
/// running when it last reported.
fn started_after_task(age_secs: u64, task_updated_at_secs: u64, now_secs: u64) -> bool {
    let started_at = now_secs.saturating_sub(age_secs);
    started_at > task_updated_at_secs.saturating_add(PID_REUSE_SLACK_SECS)
}

const EVENT_CHANNEL_CAPACITY: usize = 256;
const CODEX_CLAIM_TIMEOUT: Duration = Duration::from_secs(15);
const ROUTE_DISPATCH_PLUGIN_TIMEOUT: Duration = Duration::from_millis(1500);
const SELECT_ACCOUNT_PLUGIN_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long a `name_task` plugin may take. Naming never holds anything up, so this is
/// generous enough for a plugin that asks a model; past it the built-in namer answers.
const NAME_TASK_PLUGIN_TIMEOUT: Duration = Duration::from_secs(10);
/// The least time between two automatic renames of one task. A title that changes sooner
/// waits, and the newest one is applied when the time is up.
const AUTO_RENAME_INTERVAL: Duration = Duration::from_secs(5);
/// A task first heard of this long after it was created was not just created (it was loaded
/// from disk after a restart).
const CREATED_WINDOW_SECS: u64 = 10;
/// The most finished panes checked for reuse on one dispatch.
const MAX_REUSE_CHECKS: usize = 8;
const MAX_SCANNED_PROJECTS: usize = 200;
const MAX_LISTED_PROJECTS: usize = 25;
#[cfg(test)]
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
static TASK_ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Runtime summary returned by `GET /v1/routing`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingStatus {
    pub config_path: Option<String>,
    pub rule_count: usize,
    pub bucket_count: usize,
    pub route_dispatch_plugin: Option<String>,
    pub select_account_plugin: Option<String>,
}

#[derive(Serialize)]
struct RouteDispatchPluginRequest<'a> {
    action: &'static str,
    prompt: &'a str,
    explicit_project: Option<&'a str>,
    explicit_cwd: Option<&'a str>,
    provider: ProviderKind,
    known_projects: &'a [ProjectInfo],
    rex_sessions: &'a [RexSessionInfo],
    accounts: &'a [AccountRecord],
    default_plan: &'a RoutePlan,
}

#[derive(Serialize)]
struct SelectAccountPluginRequest<'a> {
    action: &'static str,
    request: &'a AcquireLeaseRequest,
    accounts: &'a [AccountRecord],
}

#[derive(Deserialize)]
struct SelectAccountPluginResponse {
    #[serde(default)]
    account_id: Option<String>,
}

/// Loads declarative routing configuration from `<home>/.config/vapor/routing.toml`
/// (falling back to `routing.json`). Fails open to `RoutingConfig::default()` if absent or malformed.
pub fn load_routing_config(home_dir: &Path) -> (Option<PathBuf>, RoutingConfig) {
    let config_dir = home_dir.join(".config").join("vapor");
    let toml_path = config_dir.join("routing.toml");
    let json_path = config_dir.join("routing.json");

    let (path, is_toml) = if toml_path.is_file() {
        (toml_path, true)
    } else if json_path.is_file() {
        (json_path, false)
    } else {
        return (None, RoutingConfig::default());
    };

    let read_config = || -> io::Result<String> {
        let file = std::fs::File::open(&path)?;
        let mut raw = String::new();
        file.take((vapor_core::routing_config::MAX_ROUTING_CONFIG_BYTES + 1) as u64)
            .read_to_string(&mut raw)?;
        Ok(raw)
    };
    let raw = match read_config() {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!(
                "vapord: routing: failed reading {} (failing open to defaults): {err}",
                path.display()
            );
            return (Some(path), RoutingConfig::default());
        }
    };

    let parsed = if is_toml {
        RoutingConfig::parse_toml(&raw)
    } else {
        RoutingConfig::parse_json(&raw)
    };

    match parsed {
        Ok(cfg) => (Some(path), cfg),
        Err(err) => {
            eprintln!(
                "vapord: routing: malformed config {} (failing open to defaults): {err}",
                path.display()
            );
            (Some(path), RoutingConfig::default())
        }
    }
}

fn default_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Resolves the local machine hostname for multi-host identification.
pub fn local_hostname() -> String {
    static HOST_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HOST_NAME.get_or_init(resolve_local_hostname).clone()
}

fn resolve_local_hostname() -> String {
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(output) = std::process::Command::new("hostname").arg("-s").output()
        && output.status.success()
    {
        let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    "local".to_string()
}

/// In-memory test/embedded fallback. The executable overrides this with its
/// persisted random installation ID before exposing any host routes or relay.
fn local_host_id() -> HostId {
    HostId(local_hostname())
}

fn default_plugin_registry() -> Arc<PluginRegistry> {
    let dir = default_plugins_dir(&default_home_dir());
    Arc::new(PluginRegistry::load_from_dir(&dir))
}

/// Error returned by [`DaemonState::remove_account`].
#[derive(Debug)]
pub enum RemoveAccountStateError {
    Ledger(RemoveAccountError),
    Io(io::Error),
}

/// Error returned by [`DaemonState::dispatch_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchError {
    BadRequest(String),
    Failed(String),
}

impl std::fmt::Display for DispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRequest(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DispatchError {}

/// Thread-safe, cheaply cloneable coordinator state shared across HTTP/WS handlers and background tasks.
#[derive(Clone)]
pub struct DaemonState {
    inner: Arc<DaemonStateInner>,
}

/// What the daemon remembers about a task's name while it runs. Not persisted: after a
/// restart the wrapper's next title report fills it in again.
#[derive(Debug, Clone, Default)]
struct NamingNote {
    /// The window title the client last set, as the wrapper reported it.
    terminal_title: Option<String>,
    last_auto_rename: Option<Instant>,
    /// A rename is already waiting for [`AUTO_RENAME_INTERVAL`] to pass.
    flush_scheduled: bool,
    /// Monotonic counter bumped on every manual pin/unpin so a slow unpin plugin cannot
    /// overwrite a pin or rename that arrived while it was running.
    rename_epoch: u64,
    /// Most recent automatic evaluation, including a newer terminal-title signal.
    auto_generation: u64,
    art_generation: u64,
}

/// How a task last looked to plugins, to tell what changed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenTask {
    state: TaskState,
    needs_you: bool,
    title: String,
}

impl SeenTask {
    fn of(task: &TaskRecord) -> Self {
        Self {
            state: task.state,
            needs_you: task.attention.is_some(),
            title: task.title.clone(),
        }
    }
}

/// The `task_lifecycle` transitions between how a task last looked and how it looks now.
/// `previous` is `None` for a task not seen before; it counts as created only when
/// `just_created` (a task loaded from disk is not new).
fn lifecycle_transitions(
    previous: Option<&SeenTask>,
    task: &TaskRecord,
    just_created: bool,
) -> Vec<&'static str> {
    let Some(previous) = previous else {
        return if just_created {
            vec!["created"]
        } else {
            Vec::new()
        };
    };
    let mut transitions = Vec::new();
    if previous.title != task.title {
        transitions.push("renamed");
    }
    if previous.state != task.state {
        transitions.push("state_changed");
        match task.state {
            TaskState::Idle => transitions.push("idle"),
            TaskState::Exited | TaskState::Failed
                if !matches!(previous.state, TaskState::Exited | TaskState::Failed) =>
            {
                transitions.push("exited");
            }
            _ => {}
        }
    }
    if task.attention.is_some() && !previous.needs_you {
        transitions.push("needs_you");
    }
    transitions
}

struct RuntimeNotes {
    account_import_lock: Mutex<()>,
    native_codex_displays: RwLock<Vec<vapor_providers::native_codex_display::NativeCodexDisplay>>,
    managed_codex_displays: RwLock<(
        u64,
        Vec<vapor_providers::native_codex_display::ManagedCodexDisplay>,
    )>,
    native_login: RwLock<crate::agy_login::LoginCache>,
    trail_leases: RwLock<BTreeMap<LeaseToken, (String, String)>>,
    trail_bindings: RwLock<BTreeMap<AccountId, crate::trail::Binding>>,
    sync_wake: tokio::sync::Notify,
    database: StdMutex<Option<VaporStore>>,
    naming: StdMutex<HashMap<String, NamingNote>>,
    seen: StdMutex<HashMap<String, SeenTask>>,
    /// The least time between two automatic renames of one task, in milliseconds.
    auto_rename_interval_ms: AtomicU64,
    /// Serializes Rex pane relabelling so rapid renames always apply in order.
    relabel_lock: Mutex<()>,
}

impl Default for RuntimeNotes {
    fn default() -> Self {
        Self {
            native_login: RwLock::default(),
            native_codex_displays: RwLock::default(),
            managed_codex_displays: RwLock::default(),
            account_import_lock: Mutex::default(),
            trail_leases: RwLock::default(),
            trail_bindings: RwLock::default(),
            database: StdMutex::default(),
            sync_wake: tokio::sync::Notify::new(),
            naming: StdMutex::default(),
            seen: StdMutex::default(),
            auto_rename_interval_ms: AtomicU64::new(AUTO_RENAME_INTERVAL.as_millis() as u64),
            relabel_lock: Mutex::new(()),
        }
    }
}

/// Input of the `name_task` capability.
#[derive(Serialize)]
struct NameTaskPluginRequest<'a> {
    action: &'static str,
    /// Why a name is asked for now: created, terminal_title, idle or unpinned.
    reason: &'a str,
    task: &'a TaskRecord,
    signals: &'a NameSignals,
}

/// The name a task falls back to when nothing better is known: its prompt's slug, or its
/// folder for a session started by hand.
fn base_title(task: &TaskRecord) -> String {
    if task.origin == TaskOrigin::Terminal || task.prompt.trim().is_empty() {
        let folder = Path::new(task.cwd.trim_end_matches('/'))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty());
        return folder.unwrap_or_else(|| task.cwd.clone());
    }
    make_pane_slug(extract_at_project(&task.prompt).1)
}

struct DaemonStateInner {
    runtime: Arc<RuntimeNotes>,
    ledger: Arc<RwLock<PoolLedger>>,
    tasks: Arc<StdRwLock<TaskStore>>,
    policy: RoutingPolicy,
    events: broadcast::Sender<PoolEvent>,
    state_path: Option<PathBuf>,
    tasks_path: Option<PathBuf>,
    reset_hook: Option<String>,
    plugins: Arc<PluginRegistry>,
    rex_client: Arc<dyn RexClient>,
    home_dir: Option<PathBuf>,
    host_id: HostId,
    persist_lock: Arc<Mutex<()>>,
    tasks_persist_lock: Arc<Mutex<()>>,
    dispatch_lock: Arc<Mutex<()>>,
    probe_lock: Arc<Mutex<()>>,
}

fn derive_tasks_path(state_path: Option<&Path>) -> Option<PathBuf> {
    state_path.map(|p| p.with_file_name("tasks.json"))
}

fn sanitize_bucket_label(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = false;
    for c in input.chars() {
        if out.len() >= 64 {
            break;
        }
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(c, '-' | '_' | '.' | ' ') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

fn window_in_bucket_family(window: &vapor_core::RexWindowInfo, base_window: &str) -> bool {
    let Some(label) = window.label.as_deref() else {
        return false;
    };
    let base_lower = base_window.trim().to_ascii_lowercase();
    let label_lower = label.trim().to_ascii_lowercase();
    if label_lower == base_lower {
        return true;
    }
    let prefix = format!("{base_lower}-");
    label_lower
        .strip_prefix(&prefix)
        .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

impl DaemonState {
    /// Creates a new in-memory `DaemonState` with an empty `PoolLedger`.
    pub fn new(
        policy: RoutingPolicy,
        state_path: Option<PathBuf>,
        reset_hook: Option<String>,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let tasks_path = derive_tasks_path(state_path.as_deref());
        Self {
            inner: Arc::new(DaemonStateInner {
                runtime: Arc::default(),
                ledger: Arc::new(RwLock::new(PoolLedger::new())),
                tasks: Arc::new(StdRwLock::new(TaskStore::new())),
                policy,
                events,
                state_path,
                tasks_path,
                reset_hook,
                plugins: default_plugin_registry(),
                rex_client: Arc::new(CliRexClient::new()),
                home_dir: None,
                host_id: local_host_id(),
                persist_lock: Arc::new(Mutex::new(())),
                tasks_persist_lock: Arc::new(Mutex::new(())),
                dispatch_lock: Arc::new(Mutex::new(())),
                probe_lock: Arc::new(Mutex::new(())),
            }),
        }
    }

    pub(crate) fn sync_wake(&self) -> &tokio::sync::Notify {
        &self.inner.runtime.sync_wake
    }

    pub(crate) fn database_path(&self) -> Option<PathBuf> {
        let legacy = self.inner.tasks_path.as_ref()?;
        let home = default_home_dir();
        if *legacy == home.join(".config/vapor/tasks.json") {
            Some(vapor_store::default_vapor_db_path(&home))
        } else {
            Some(legacy.with_file_name("vapor.db"))
        }
    }

    pub fn vapor_store(&self) -> io::Result<VaporStore> {
        let mut slot = self
            .inner
            .runtime
            .database
            .lock()
            .map_err(|_| io::Error::other("database lock poisoned"))?;
        if let Some(db) = slot.as_ref() {
            return Ok(db.clone());
        }
        let db = match &self.inner.tasks_path {
            None => VaporStore::open_in_memory(&self.inner.host_id.0),
            Some(legacy) => {
                let path = self
                    .database_path()
                    .ok_or_else(|| io::Error::other("missing database path"))?;
                VaporStore::open(&path, &self.inner.host_id.0).and_then(|db| {
                    db.import_legacy_tasks_json_once(legacy)?;
                    Ok(db)
                })
            }
        }
        .map_err(io::Error::other)?;
        *slot = Some(db.clone());
        Ok(db)
    }

    /// Loads persisted account state from `state_path` if present, or starts with an empty ledger.
    pub fn load_or_new(
        policy: RoutingPolicy,
        state_path: Option<PathBuf>,
        reset_hook: Option<String>,
    ) -> io::Result<Self> {
        Self::load_for_host(policy, state_path, reset_hook, local_host_id())
    }

    pub fn load_for_host(
        policy: RoutingPolicy,
        state_path: Option<PathBuf>,
        reset_hook: Option<String>,
        host_id: HostId,
    ) -> io::Result<Self> {
        let mut ledger = PoolLedger::new();
        if let Some(ref path) = state_path {
            match load_snapshot(path) {
                Ok(snapshot) => {
                    if let Some(raw) = snapshot.metadata.get("lease_token_watermark") {
                        let watermark = raw.parse::<u64>().map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "invalid lease token watermark",
                            )
                        })?;
                        ledger.restore_token_watermark(watermark);
                    }
                    for account in snapshot.accounts {
                        ledger.upsert_account(account);
                    }
                    ledger.restore_leases(snapshot.leases, Self::now_secs());
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }

        let tasks_path = derive_tasks_path(state_path.as_deref())
            .or_else(|| Some(default_home_dir().join(".config/vapor/tasks.json")));
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let state = Self {
            inner: Arc::new(DaemonStateInner {
                runtime: Arc::default(),
                ledger: Arc::new(RwLock::new(ledger)),
                tasks: Arc::new(StdRwLock::new(TaskStore::new())),
                policy,
                events,
                state_path,
                tasks_path,
                reset_hook,
                plugins: default_plugin_registry(),
                rex_client: Arc::new(CliRexClient::new()),
                home_dir: None,
                host_id,
                persist_lock: Arc::new(Mutex::new(())),
                tasks_persist_lock: Arc::new(Mutex::new(())),
                dispatch_lock: Arc::new(Mutex::new(())),
                probe_lock: Arc::new(Mutex::new(())),
            }),
        };
        if state.inner.tasks_path.is_some() {
            let db = state.vapor_store()?;
            *state
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store poisoned"))? =
                TaskStore::from_database(&db)?;
        }
        Ok(state)
    }

    /// Replaces the active `PluginRegistry` on this `DaemonState`.
    pub fn with_plugins(self, plugins: PluginRegistry) -> Self {
        Self {
            inner: Arc::new(DaemonStateInner {
                runtime: Arc::clone(&self.inner.runtime),
                ledger: Arc::clone(&self.inner.ledger),
                tasks: Arc::clone(&self.inner.tasks),
                policy: self.inner.policy.clone(),
                events: self.inner.events.clone(),
                state_path: self.inner.state_path.clone(),
                tasks_path: self.inner.tasks_path.clone(),
                reset_hook: self.inner.reset_hook.clone(),
                plugins: Arc::new(plugins),
                rex_client: Arc::clone(&self.inner.rex_client),
                home_dir: self.inner.home_dir.clone(),
                host_id: self.inner.host_id.clone(),
                persist_lock: Arc::clone(&self.inner.persist_lock),
                tasks_persist_lock: Arc::clone(&self.inner.tasks_persist_lock),
                dispatch_lock: Arc::clone(&self.inner.dispatch_lock),
                probe_lock: Arc::clone(&self.inner.probe_lock),
            }),
        }
    }

    /// Replaces the active `RexClient` implementation (e.g., injecting a mock in tests).
    pub fn with_rex_client(self, rex_client: Arc<dyn RexClient>) -> Self {
        Self {
            inner: Arc::new(DaemonStateInner {
                runtime: Arc::clone(&self.inner.runtime),
                ledger: Arc::clone(&self.inner.ledger),
                tasks: Arc::clone(&self.inner.tasks),
                policy: self.inner.policy.clone(),
                events: self.inner.events.clone(),
                state_path: self.inner.state_path.clone(),
                tasks_path: self.inner.tasks_path.clone(),
                reset_hook: self.inner.reset_hook.clone(),
                plugins: Arc::clone(&self.inner.plugins),
                rex_client,
                home_dir: self.inner.home_dir.clone(),
                host_id: self.inner.host_id.clone(),
                persist_lock: Arc::clone(&self.inner.persist_lock),
                tasks_persist_lock: Arc::clone(&self.inner.tasks_persist_lock),
                dispatch_lock: Arc::clone(&self.inner.dispatch_lock),
                probe_lock: Arc::clone(&self.inner.probe_lock),
            }),
        }
    }

    /// Overrides the home directory used for local account discovery and probing (useful in tests).
    pub fn with_home_dir(self, home_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(DaemonStateInner {
                runtime: Arc::clone(&self.inner.runtime),
                ledger: Arc::clone(&self.inner.ledger),
                tasks: Arc::clone(&self.inner.tasks),
                policy: self.inner.policy.clone(),
                events: self.inner.events.clone(),
                state_path: self.inner.state_path.clone(),
                tasks_path: self.inner.tasks_path.clone(),
                reset_hook: self.inner.reset_hook.clone(),
                plugins: Arc::clone(&self.inner.plugins),
                rex_client: Arc::clone(&self.inner.rex_client),
                home_dir: Some(home_dir),
                host_id: self.inner.host_id.clone(),
                persist_lock: Arc::clone(&self.inner.persist_lock),
                tasks_persist_lock: Arc::clone(&self.inner.tasks_persist_lock),
                dispatch_lock: Arc::clone(&self.inner.dispatch_lock),
                probe_lock: Arc::clone(&self.inner.probe_lock),
            }),
        }
    }

    /// Overrides the local `HostId` stamped onto discovered projects and dispatched tasks.
    pub fn with_host_id(self, host_id: HostId) -> Self {
        Self {
            inner: Arc::new(DaemonStateInner {
                runtime: Arc::clone(&self.inner.runtime),
                ledger: Arc::clone(&self.inner.ledger),
                tasks: Arc::clone(&self.inner.tasks),
                policy: self.inner.policy.clone(),
                events: self.inner.events.clone(),
                state_path: self.inner.state_path.clone(),
                tasks_path: self.inner.tasks_path.clone(),
                reset_hook: self.inner.reset_hook.clone(),
                plugins: Arc::clone(&self.inner.plugins),
                rex_client: Arc::clone(&self.inner.rex_client),
                home_dir: self.inner.home_dir.clone(),
                host_id,
                persist_lock: Arc::clone(&self.inner.persist_lock),
                tasks_persist_lock: Arc::clone(&self.inner.tasks_persist_lock),
                dispatch_lock: Arc::clone(&self.inner.dispatch_lock),
                probe_lock: Arc::clone(&self.inner.probe_lock),
            }),
        }
    }

    /// Returns this daemon's local `HostId`.
    pub fn host_id(&self) -> &HostId {
        &self.inner.host_id
    }

    pub(crate) fn effective_home_dir(&self) -> PathBuf {
        self.inner.home_dir.clone().unwrap_or_else(default_home_dir)
    }

    /// Current Unix timestamp in seconds.
    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    /// Returns the underlying ledger lock.
    pub fn ledger(&self) -> &Arc<RwLock<PoolLedger>> {
        &self.inner.ledger
    }

    /// Returns the active routing policy.
    pub fn policy(&self) -> &RoutingPolicy {
        &self.inner.policy
    }

    /// Returns the broadcast sender for `PoolEvent` push notifications.
    pub fn event_tx(&self) -> &broadcast::Sender<PoolEvent> {
        &self.inner.events
    }

    /// Subscribes to live `PoolEvent` broadcasts.
    pub fn subscribe(&self) -> broadcast::Receiver<PoolEvent> {
        self.inner.events.subscribe()
    }

    /// Broadcasts `event` on the live event channel, updates any linked task record,
    /// and fans it out to subscribed plugins.
    pub fn emit_event(&self, event: PoolEvent) {
        let updated_task = if matches!(
            event,
            PoolEvent::LeaseAcquired(_)
                | PoolEvent::SessionStarted { .. }
                | PoolEvent::LimitHit { .. }
                | PoolEvent::HandoffCommitted(_)
                | PoolEvent::SessionEnded { .. }
                | PoolEvent::SessionStatus { .. }
        ) {
            self.inner
                .tasks
                .write()
                .ok()
                .and_then(|mut store| store.apply_pool_event(&event, Self::now_secs()))
        } else {
            None
        };

        if let PoolEvent::SessionTitle { session_id, title } = &event {
            self.observe_terminal_title(session_id, title);
        }
        if !event.is_host_local() {
            self.publish(event);
        }

        if let Some(task) = updated_task {
            // A session someone started in their own terminal leaves no history: once it
            // ends its row is gone, instead of piling up under "Done".
            let ended = matches!(task.state, TaskState::Exited | TaskState::Failed);
            let task_event = if ended && task.origin == TaskOrigin::Terminal {
                if let Ok(mut store) = self.inner.tasks.write() {
                    store.remove(&task.id);
                }
                // The row goes away, but plugins still hear that the session ended.
                self.note_lifecycle(&task);
                PoolEvent::TaskRemoved { task_id: task.id }
            } else {
                PoolEvent::TaskUpdated(task)
            };
            self.publish(task_event);
            if tokio::runtime::Handle::try_current().is_ok() {
                let state = self.clone();
                spawn_background(async move {
                    if let Err(err) = state.persist_tasks().await {
                        eprintln!("vapord: failed to persist vapor.db: {err}");
                    }
                });
            }
        }
    }

    /// Sends an event to plugins and live subscribers, and tells `task_lifecycle` plugins
    /// what changed about a task.
    fn publish(&self, event: PoolEvent) {
        match &event {
            PoolEvent::TaskUpdated(task) => self.note_lifecycle(task),
            PoolEvent::TaskRemoved { task_id } => {
                if let Ok(mut seen) = self.inner.runtime.seen.lock() {
                    seen.remove(task_id);
                }
                if let Ok(mut naming) = self.inner.runtime.naming.lock() {
                    naming.remove(task_id);
                }
            }
            _ => {}
        }
        self.inner.plugins.dispatch_event(&event);
        let _ = self.inner.events.send(event);
    }

    /// Works out what changed about `task` since plugins last saw it and sends each change
    /// as a `task_lifecycle` event. Fire and forget: nothing waits on a plugin.
    fn note_lifecycle(&self, task: &TaskRecord) {
        let previous = match self.inner.runtime.seen.lock() {
            Ok(mut seen) => seen.insert(task.id.clone(), SeenTask::of(task)),
            Err(_) => return,
        };
        let just_created =
            Self::now_secs().saturating_sub(task.created_at_secs) <= CREATED_WINDOW_SECS;
        let transitions = lifecycle_transitions(previous.as_ref(), task, just_created);
        if transitions.is_empty() {
            return;
        }
        // Ask on creation and turn completion. Restoration and remote updates never schedule
        // model work for another host's session.
        if transitions.iter().any(|t| matches!(*t, "created" | "idle"))
            && !task.title_pinned
            && task.host_id.as_ref().is_none_or(|id| id == self.host_id())
            && (!task.prompt.trim().is_empty()
                || self
                    .inner
                    .plugins
                    .active_capability_plugin("name_task")
                    .is_some())
        {
            let reason = if transitions.contains(&"created") {
                "created"
            } else {
                "idle"
            };
            self.schedule_auto_name(task.id.clone(), reason, Duration::ZERO);
        }
        if !self.inner.plugins.has_subscriber("task_lifecycle") {
            return;
        }
        let terminal_title = self.terminal_title_of(&task.id);
        for transition in transitions {
            let payload = serde_json::json!({
                "event": "task_lifecycle",
                "transition": transition,
                "task": task,
                "previous_state": previous.as_ref().map(|seen| seen.state),
                "previous_title": previous.as_ref().map(|seen| seen.title.as_str()),
                "terminal_title": terminal_title,
            });
            let mut env = task_env(task);
            env.push(("VAPOR_TRANSITION".to_string(), transition.to_string()));
            env.push((
                "VAPOR_TERMINAL_TITLE".to_string(),
                terminal_title.clone().unwrap_or_default(),
            ));
            self.inner
                .plugins
                .dispatch_payload("task_lifecycle", payload.to_string(), env);
        }
    }

    fn terminal_title_of(&self, task_id: &str) -> Option<String> {
        self.inner
            .runtime
            .naming
            .lock()
            .ok()?
            .get(task_id)?
            .terminal_title
            .clone()
    }

    /// Records the window title a session's client set and renames its task to follow it.
    fn observe_terminal_title(&self, session_id: &vapor_proto::SessionId, title: &str) {
        let Some(task) = self.inner.tasks.read().ok().and_then(|store| {
            store
                .list()
                .into_iter()
                .find(|task| task.session_id.as_ref() == Some(session_id))
        }) else {
            return;
        };
        let title = title.trim();
        let changed = match self.inner.runtime.naming.lock() {
            Ok(mut naming) => {
                let note = naming.entry(task.id.clone()).or_default();
                let new = (!title.is_empty()).then(|| title.to_string());
                let changed = note.terminal_title != new;
                note.terminal_title = new;
                changed
            }
            Err(_) => false,
        };
        if changed && !task.title_pinned {
            self.schedule_auto_name(task.id, "terminal_title", Duration::ZERO);
        }
    }

    /// Names `task_id` automatically after `delay`, off the caller's path.
    fn schedule_auto_name(&self, task_id: String, reason: &'static str, delay: Duration) {
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let state = self.clone();
        spawn_background(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
                if let Ok(mut naming) = state.inner.runtime.naming.lock()
                    && let Some(note) = naming.get_mut(&task_id)
                {
                    note.flush_scheduled = false;
                }
            }
            state.auto_name_task(&task_id, reason).await;
        });
    }

    /// The name the namer gives `task` now: a `name_task` plugin's answer, or the built-in
    /// namer's when there is no such plugin or it failed. `None` keeps the current name.
    async fn propose_task_name(&self, task: &TaskRecord, reason: &str) -> NameTaskOutput {
        let signals = NameSignals {
            terminal_title: self.terminal_title_of(&task.id),
            prompt: task.prompt.clone(),
            cwd: task.cwd.clone(),
            headline: task.headline.clone(),
            state: wire_word(&task.state),
        };
        let request = NameTaskPluginRequest {
            action: "name_task",
            reason,
            task,
            signals: &signals,
        };
        if let Ok(payload) = serde_json::to_string(&request) {
            let mut env = task_env(task);
            env.push((
                "VAPOR_TERMINAL_TITLE".to_string(),
                signals.terminal_title.clone().unwrap_or_default(),
            ));
            env.push(("VAPOR_NAME_REASON".to_string(), reason.to_string()));
            match self
                .inner
                .plugins
                .invoke_raw_action("name_task", payload, env, Some(NAME_TASK_PLUGIN_TIMEOUT))
                .await
            {
                Some(Ok((plugin, stdout))) => match parse_name_answer(&stdout) {
                    Ok(title) => {
                        return NameTaskOutput {
                            title,
                            ..Default::default()
                        };
                    }
                    Err(err) => {
                        let err = format!("plugin '{plugin}' gave an unusable name: {err}");
                        self.inner.plugins.record_failure(&plugin, &err);
                        eprintln!("vapord: {err}; using the built-in namer");
                    }
                },
                Some(Err(err)) => {
                    eprintln!("vapord: name_task plugin failed ({err}); using the built-in namer");
                }
                None => {}
            }
        }
        if let Ok(db) = self.vapor_store()
            && let Ok(context) = serde_json::to_value(request)
        {
            let result = crate::blocking::run(move || {
                let mut answer = crate::plugin_host::plugin_name(&db, context)?.unwrap_or_default();
                // The generator persists its own bytes before publishing metadata. For an
                // existing plugin-supplied reference, accept only an available PNG.
                if answer.use_local_icon
                    || answer
                        .facets
                        .get("session-art")
                        .and_then(|art| art["icon_sha256"].as_str())
                        .is_some_and(|sha| {
                            !db.get_blob(sha)
                                .ok()
                                .flatten()
                                .is_some_and(|b| b.mime == "image/png")
                        })
                {
                    answer.facets.remove("session-art");
                }
                Ok::<_, String>(answer)
            })
            .await;
            if let Ok(Ok(mut answer)) = result {
                if answer.use_local_title
                    && !signals.prompt.trim().is_empty()
                    && builtin_session_name(&signals).is_none()
                    && (reason == "unpinned"
                        || task.title.is_empty()
                        || task.title == base_title(task))
                {
                    let socket = self.effective_home_dir().join(".local/state/vapor/ml.sock");
                    if let Some(title) =
                        crate::workspace_http::ml_title(&socket, &signals.prompt).await
                    {
                        answer.title = Some(title);
                    }
                }
                answer.title = answer.title.or_else(|| builtin_session_name(&signals));
                return answer;
            }
        }
        NameTaskOutput {
            title: builtin_session_name(&signals),
            ..Default::default()
        }
    }

    /// Renames a task to follow its work, unless a person pinned its name. At most one
    /// automatic rename per task every [`AUTO_RENAME_INTERVAL`]; a change that comes sooner
    /// is applied when the interval is up.
    async fn auto_name_task(&self, task_id: &str, reason: &'static str) {
        let Some(task) = self.get_task(task_id) else {
            return;
        };
        if task.title_pinned {
            return;
        }
        let wait = match self.inner.runtime.naming.lock() {
            Ok(mut naming) => {
                let note = naming.entry(task_id.to_string()).or_default();
                let interval = Duration::from_millis(
                    self.inner
                        .runtime
                        .auto_rename_interval_ms
                        .load(Ordering::Relaxed),
                );
                let wait = note
                    .last_auto_rename
                    .map(|at| interval.saturating_sub(at.elapsed()))
                    .filter(|wait| !wait.is_zero());
                match wait {
                    Some(_) if note.flush_scheduled => return,
                    Some(wait) => {
                        note.flush_scheduled = true;
                        Some(wait)
                    }
                    None => None,
                }
            }
            Err(_) => return,
        };
        if let Some(wait) = wait {
            self.schedule_auto_name(task_id.to_string(), reason, wait);
            return;
        }

        let epoch = {
            let Ok(mut notes) = self.inner.runtime.naming.lock() else {
                return;
            };
            let note = notes.entry(task_id.to_owned()).or_default();
            note.auto_generation = note.auto_generation.wrapping_add(1);
            (note.rename_epoch, note.auto_generation)
        };
        let answer = self.propose_task_name(&task, reason).await;
        let (renamed, generate_art, title_changed) = {
            let Ok(mut store) = self.inner.tasks.write() else {
                return;
            };
            let Some(mut current) = store.get(task_id) else {
                return;
            };
            let Ok(mut notes) = self.inner.runtime.naming.lock() else {
                return;
            };
            let Some(note) = notes.get_mut(task_id) else {
                return;
            };
            if current.title_pinned
                || (note.rename_epoch, note.auto_generation) != epoch
                || current.title != task.title
            {
                return;
            }
            let changed_title = answer
                .title
                .as_ref()
                .is_some_and(|title| title != &current.title);
            let changed_facets = answer
                .facets
                .iter()
                .any(|(key, value)| current.facets.get(key) != Some(value));
            let owns_art = answer.facets.contains_key("session-art");
            let generate_art = !owns_art
                && (changed_title
                    || (answer.use_local_icon && !current.facets.contains_key("session-art")));
            if !changed_title && !changed_facets && !generate_art {
                return;
            }
            if let Some(title) = answer.title {
                current.title = title;
            }
            current.facets.extend(answer.facets);
            current.updated_at_secs = Self::now_secs();
            note.last_auto_rename = Some(Instant::now());
            drop(notes);
            if changed_title || changed_facets {
                store.upsert(current.clone());
                self.publish(PoolEvent::TaskUpdated(current.clone()));
            }
            (
                current,
                generate_art.then_some(answer.use_local_icon),
                changed_title,
            )
        };
        self.after_rename(renamed, generate_art, title_changed)
            .await;
    }

    /// Persists a renamed task, relabels its Rex pane and refreshes requested art.
    async fn after_rename(
        &self,
        task: TaskRecord,
        generate_art: Option<bool>,
        title_changed: bool,
    ) {
        let generation = generate_art.map(|allow_model| {
            let mut notes = self
                .inner
                .runtime
                .naming
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let note = notes.entry(task.id.clone()).or_default();
            note.art_generation = note.art_generation.wrapping_add(1);
            (allow_model, note.art_generation)
        });
        if let Err(err) = self.persist_tasks().await {
            eprintln!("vapord: failed to persist vapor.db after a rename: {err}");
        }
        if title_changed {
            self.relabel_rex_block(&task);
        }
        if let Some((allow_model, generation)) = generation {
            let state = self.clone();
            spawn_background(async move {
                state.update_art(task, allow_model, generation).await;
            });
        }
    }

    async fn update_art(&self, task: TaskRecord, allow_model: bool, generation: u64) {
        let Ok(db) = self.vapor_store() else { return };
        let seed = format!("{}:{}", task.project, task.title);
        let art = if allow_model
            && let Some(art) = crate::workspace_http::ml_icon(
                &self.effective_home_dir().join(".local/state/vapor/ml.sock"),
                &seed,
                &task.title,
            )
            .await
        {
            art
        } else {
            let db = db.clone();
            let Ok(Ok(art)) = crate::blocking::run(move || {
                crate::plugin_host::generate_procedural_art(&db, seed)
            })
            .await
            else {
                return;
            };
            art
        };
        let state = self.clone();
        // Take the same cache-before-SQLite lock order used by persist_tasks/merge_remote_tasks.
        // The generated bytes remain unreferenced until the task's update wins.
        let committed = crate::blocking::run(move || {
            let mut tasks = state.inner.tasks.write().ok()?;
            let mut current = tasks.get(&task.id)?;
            let notes = state.inner.runtime.naming.lock().ok()?;
            if notes.get(&task.id)?.art_generation != generation
                || current.title != task.title
                || current.project != task.project
                || current.title_pinned != task.title_pinned
                || current.facets.get("session-art") != task.facets.get("session-art")
            {
                return None;
            }
            let facet = art.store(&db, current.facets.get("session-art")).ok()?;
            current.facets.insert("session-art".into(), facet);
            tasks.upsert(current.clone());
            drop(notes);
            drop(tasks);
            state.publish(PoolEvent::TaskUpdated(current));
            Some(())
        })
        .await;
        if !matches!(committed, Ok(Some(()))) {
            return;
        }
        if let Err(error) = self.persist_tasks().await {
            eprintln!("vapord: session art persistence failed: {error}");
        }
    }

    /// Gives a dispatched task's Rex pane a label that follows its title. Best effort, and
    /// only for panes the daemon made: a pane a person opened keeps the label they see.
    /// Window labels are left alone, since routing finds a task's group by them.
    fn relabel_rex_block(&self, task: &TaskRecord) {
        if task.origin != TaskOrigin::Dispatch
            || task.rex_block.is_none()
            || task.host_id.as_ref().is_some_and(|id| id != self.host_id())
        {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let state = self.clone();
        let task_id = task.id.clone();
        spawn_background(async move {
            let _guard = state.inner.runtime.relabel_lock.lock().await;
            let Some(latest) = state.get_task(&task_id) else {
                return;
            };
            let Some(block_id) = latest.rex_block.clone() else {
                return;
            };
            let slug = make_pane_slug(&latest.title);
            let rex = Arc::clone(&state.inner.rex_client);
            let _ = crate::blocking::run(move || {
                if !latest.rex_session.is_empty()
                    && rex
                        .rename_block(&latest.rex_session, &block_id, &slug)
                        .is_ok()
                {
                    return;
                }
                let sessions = rex.list_sessions().unwrap_or_default();
                let target = locate_focus_target(
                    &sessions,
                    &latest.rex_session,
                    latest.rex_window.as_deref(),
                    Some(block_id.as_str()),
                );
                if let (Some(session), Some(block)) = (target.session_id, target.block_id) {
                    let _ = rex.rename_block(&session, &block, &slug);
                }
            })
            .await;
        });
    }

    /// Pins `title` as the task's name, or with `None` (or a blank title) unpins it and
    /// returns the task to its automatic name. `Ok(None)` when there is no such task.
    pub async fn rename_task(
        &self,
        id: &str,
        title: Option<&str>,
    ) -> io::Result<Option<TaskRecord>> {
        let pinned = title.and_then(tidy_title);
        let Some(task) = self.get_task(id) else {
            return Ok(None);
        };
        let epoch = {
            let mut notes = self
                .inner
                .runtime
                .naming
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let note = notes.entry(id.to_string()).or_default();
            note.rename_epoch = note.rename_epoch.wrapping_add(1);
            note.rename_epoch
        };
        let answer = match &pinned {
            Some(title) => NameTaskOutput {
                title: Some(title.clone()),
                use_local_icon: true,
                ..Default::default()
            },
            None => {
                let mut unpinned = task.clone();
                unpinned.title_pinned = false;
                self.propose_task_name(&unpinned, "unpinned").await
            }
        };
        let generate_art =
            (!answer.facets.contains_key("session-art")).then_some(answer.use_local_icon);
        let renamed = {
            let mut store = self
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store lock poisoned"))?;
            let Some(mut current) = store.get(id) else {
                return Ok(None);
            };
            if pinned.is_none() {
                let latest_epoch = self
                    .inner
                    .runtime
                    .naming
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(id)
                    .map(|n| n.rename_epoch);
                if latest_epoch != Some(epoch) {
                    return Ok(Some(current));
                }
            }
            current.title = answer.title.unwrap_or_else(|| base_title(&task));
            current.facets.extend(answer.facets);
            current.title_pinned = pinned.is_some();
            current.updated_at_secs = Self::now_secs();
            store.upsert(current.clone());
            self.publish(PoolEvent::TaskUpdated(current.clone()));
            current
        };
        self.after_rename(renamed.clone(), generate_art, true).await;
        Ok(Some(renamed))
    }

    /// Marks the panes of finished dispatched tasks in `(session_id, base_window)` as free to
    /// take over, after checking with Rex that their program really ended. Scoping the check
    /// to the target session and window family ensures exited panes in other projects cannot
    /// exhaust [`MAX_REUSE_CHECKS`] or add extra `rex` calls.
    async fn mark_reusable_slots(
        &self,
        sessions: &mut [RexSessionInfo],
        session_id: &str,
        base_window: &str,
    ) -> bool {
        let finished: Vec<String> = self
            .list_tasks()
            .into_iter()
            .filter(|task| {
                task.state == TaskState::Exited
                    && task.origin == TaskOrigin::Dispatch
                    && task
                        .host_id
                        .as_ref()
                        .is_none_or(|h| h == &self.inner.host_id)
            })
            .filter_map(|task| task.rex_block)
            .collect();
        let mut candidates = Vec::new();
        for (si, session) in sessions.iter().enumerate() {
            if session.id != session_id {
                continue;
            }
            for (wi, window) in session.windows.iter().enumerate() {
                if !window_in_bucket_family(window, base_window) {
                    continue;
                }
                for (bi, slot) in window.slots.iter().enumerate() {
                    if !slot.reusable
                        && finished.contains(&slot.block_id)
                        && candidates.len() < MAX_REUSE_CHECKS
                    {
                        candidates.push((si, wi, bi, session.id.clone(), slot.block_id.clone()));
                    }
                }
            }
        }
        if candidates.is_empty() {
            return false;
        }
        let rex = Arc::clone(&self.inner.rex_client);
        let ended = crate::blocking::run(move || {
            candidates
                .into_iter()
                .filter(|(_, _, _, session, block)| {
                    matches!(
                        rex.block_process(session, block),
                        Ok(Some(BlockProcess::Exited))
                    )
                })
                .map(|(si, wi, bi, _, _)| (si, wi, bi))
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for &(si, wi, bi) in &ended {
            sessions[si].windows[wi].slots[bi].reusable = true;
        }
        !ended.is_empty()
    }

    /// Scans the plugins folder again and returns the plugins now loaded.
    pub fn reload_plugins(&self) -> Vec<PluginInfo> {
        self.inner.plugins.reload();
        self.inner.plugins.list_info()
    }

    /// Lists known local git repositories under `~/src` merged with active Rex sessions.
    pub async fn list_projects(&self) -> Vec<ProjectInfo> {
        let home = self.effective_home_dir();
        let host_id = self.inner.host_id.clone();
        let rex = Arc::clone(&self.inner.rex_client);
        let sessions = crate::blocking::run(move || rex.list_sessions().unwrap_or_default())
            .await
            .unwrap_or_default();
        let host_for_scan = host_id.clone();
        let scanned = crate::blocking::run(move || scan_src_git_repos(&home, &host_for_scan))
            .await
            .unwrap_or_default();
        let mut projects =
            cap_listed_projects(merge_projects_with_rex(scanned, &sessions, &host_id));
        let home = self.effective_home_dir();
        for project in &mut projects {
            project.facet_id = vapor_store::facets::project_id(Path::new(&project.path), &home);
        }
        let mut bags = self
            .entity_facets(
                "project",
                projects.iter().map(|p| p.facet_id.clone()).collect(),
            )
            .await;
        for project in &mut projects {
            project.facets = bags.remove(&project.facet_id).unwrap_or_default();
        }
        projects
    }

    /// Routes `req` into Rex via `route_dispatch`, spawns the Rex session/window/block,
    /// stores the `TaskRecord`, persists `vapor.db`, and broadcasts `PoolEvent::TaskUpdated`.
    pub async fn dispatch_task(
        &self,
        req: DispatchRequest,
    ) -> Result<DispatchResponse, DispatchError> {
        if req
            .host_id
            .as_ref()
            .is_some_and(|host| host != &self.inner.host_id)
        {
            return Err(DispatchError::BadRequest(
                "dispatch targets a different host".to_string(),
            ));
        }
        let prompt = req.prompt.trim().to_string();
        let (_at_project, prompt_body) = extract_at_project(&prompt);
        if prompt.is_empty() || prompt_body.trim().is_empty() {
            return Err(DispatchError::BadRequest(
                "prompt must not be empty".to_string(),
            ));
        }

        let validated_cwd = match req.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(cwd) => {
                if !Path::new(cwd).is_dir() {
                    return Err(DispatchError::BadRequest(format!(
                        "cwd `{cwd}` does not exist or is not a directory"
                    )));
                }
                Some(cwd)
            }
            None => None,
        };

        // Serialize list_sessions -> route_dispatch -> spawn so concurrent dispatches
        // never race on the same Rex topology snapshot or exceed pane density caps.
        let _dispatch_guard = self.inner.dispatch_lock.lock().await;

        let home = self.effective_home_dir();
        let default_cwd = home.to_string_lossy().into_owned();
        let rex_for_list = Arc::clone(&self.inner.rex_client);
        let mut rex_sessions =
            crate::blocking::run(move || rex_for_list.list_sessions().unwrap_or_default())
                .await
                .unwrap_or_default();
        let home_for_scan = home.clone();
        let host_id = self.inner.host_id.clone();
        let host_for_scan = host_id.clone();
        let scanned =
            crate::blocking::run(move || scan_src_git_repos(&home_for_scan, &host_for_scan))
                .await
                .unwrap_or_default();
        let known_projects = merge_projects_with_rex(scanned, &rex_sessions, &host_id);

        let (_, mut routing_config) = load_routing_config(&home);
        for rule in &mut routing_config.rules {
            if rule
                .set_cwd
                .as_deref()
                .is_some_and(|cwd| !Path::new(cwd.trim()).is_dir())
            {
                eprintln!(
                    "vapord: routing rule returned an unavailable cwd; ignoring cwd override"
                );
                rule.set_cwd = None;
            }
        }
        let mut resolved = resolve_dispatch_with_config(
            &prompt,
            req.project.as_deref(),
            validated_cwd,
            req.provider,
            &known_projects,
            &rex_sessions,
            &default_cwd,
            DEFAULT_MAX_PANES_PER_WINDOW,
            &routing_config,
        );
        // Every group is full. Before opening another, see whether a finished task's pane
        // can give up its place.
        if let RoutePlacement::NewWindow { ref session_id } = resolved.plan.placement.clone()
            && self
                .mark_reusable_slots(
                    &mut rex_sessions,
                    session_id,
                    resolved.intent.window_label(),
                )
                .await
        {
            resolved = resolve_dispatch_with_config(
                &prompt,
                req.project.as_deref(),
                validated_cwd,
                req.provider,
                &known_projects,
                &rex_sessions,
                &default_cwd,
                DEFAULT_MAX_PANES_PER_WINDOW,
                &routing_config,
            );
        }

        let mut plan = resolved.plan;
        let mut provider = resolved.provider;

        if self
            .inner
            .plugins
            .active_capability_plugin("route_dispatch")
            .is_some()
        {
            let accounts = self.snapshot().await.accounts;
            let plugin_req = RouteDispatchPluginRequest {
                action: "route_dispatch",
                prompt: &prompt,
                explicit_project: req.project.as_deref(),
                explicit_cwd: validated_cwd,
                provider,
                known_projects: &known_projects,
                rex_sessions: &rex_sessions,
                accounts: &accounts,
                default_plan: &plan,
            };
            match self
                .inner
                .plugins
                .invoke_json_action::<_, RouteOverride>(
                    "route_dispatch",
                    &plugin_req,
                    Some(ROUTE_DISPATCH_PLUGIN_TIMEOUT),
                )
                .await
            {
                Some(Ok((plugin_name, mut resp))) => {
                    if let Some(ref override_cwd) = resp.cwd
                        && !Path::new(override_cwd.trim()).is_dir()
                    {
                        eprintln!(
                            "vapord: route_dispatch plugin '{plugin_name}' returned unavailable cwd; ignoring cwd override"
                        );
                        resp.cwd = None;
                    }
                    let base_intent = resolved.intent.clone();
                    let target_bucket = resp
                        .window_label
                        .as_deref()
                        .map(sanitize_bucket_label)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| base_intent.window_label().to_string());
                    plan = apply_route_override(
                        base_intent.clone(),
                        &resp,
                        &rex_sessions,
                        resolved.max_panes_per_window,
                    );
                    if let RoutePlacement::NewWindow { ref session_id } = plan.placement.clone()
                        && self
                            .mark_reusable_slots(&mut rex_sessions, session_id, &target_bucket)
                            .await
                    {
                        plan = apply_route_override(
                            base_intent,
                            &resp,
                            &rex_sessions,
                            resolved.max_panes_per_window,
                        );
                    }
                    if let Some(override_provider) = resp.provider {
                        provider = override_provider;
                    }
                }
                Some(Err(err)) => {
                    eprintln!(
                        "vapord: route_dispatch plugin failed (failing open to default_plan): {err}"
                    );
                }
                None => {}
            }
        }
        let now = Self::now_secs();
        let seq = TASK_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let task_id = format!("task-{now}-{seq}");

        let initial_record = TaskRecord {
            id: task_id.clone(),
            prompt,
            title: plan.pane_label.clone(),
            provider,
            cwd: plan.cwd.clone(),
            project: plan.project.clone(),
            rex_session: plan.session_label.clone(),
            rex_window: Some(plan.window_label.clone()),
            rex_block: None,
            account_id: None,
            session_id: None,
            pid: None,
            state: TaskState::Launching,
            headline: format!("Launching in {}/{}", plan.session_label, plan.window_label),
            created_at_secs: now,
            updated_at_secs: now,
            host_id: Some(host_id),
            tier: None,
            model: None,
            attention: None,
            origin: TaskOrigin::Dispatch,
            title_pinned: false,
            facets: BTreeMap::new(),
        };

        {
            let mut store = self
                .inner
                .tasks
                .write()
                .map_err(|_| DispatchError::Failed("task store lock poisoned".to_string()))?;
            store.upsert(initial_record.clone());
        }

        let rex_for_spawn = Arc::clone(&self.inner.rex_client);
        let plan_for_spawn = plan.clone();
        let task_id_for_spawn = task_id.clone();
        let spawn_result = crate::blocking::run(move || match &plan_for_spawn.placement {
            RoutePlacement::NewSession => rex_for_spawn.create_session(
                &plan_for_spawn.session_label,
                &plan_for_spawn.cwd,
                &plan_for_spawn.window_label,
                &plan_for_spawn.pane_label,
                &task_id_for_spawn,
                provider,
            ),
            RoutePlacement::NewWindow { session_id } => rex_for_spawn.create_window(
                session_id,
                &plan_for_spawn.cwd,
                &plan_for_spawn.window_label,
                &plan_for_spawn.pane_label,
                &task_id_for_spawn,
                provider,
            ),
            RoutePlacement::SplitBlock {
                session_id,
                window_id,
                anchor_block_id,
                direction,
                replaces_anchor,
            } => {
                let spawned = rex_for_spawn.split_block(
                    session_id,
                    window_id,
                    anchor_block_id,
                    *direction,
                    &plan_for_spawn.cwd,
                    &plan_for_spawn.pane_label,
                    &task_id_for_spawn,
                    provider,
                );
                // The new pane took half of a finished one: close that one so the new pane
                // has its whole place.
                if *replaces_anchor && spawned.is_ok() {
                    let _ = rex_for_spawn.close_block(session_id, anchor_block_id);
                }
                spawned
            }
        })
        .await
        .map_err(|e| DispatchError::Failed(format!("rex dispatch task panicked: {e}")))?;

        match spawn_result {
            Ok(spawned) => {
                let updated = {
                    let mut store = self.inner.tasks.write().map_err(|_| {
                        DispatchError::Failed("task store lock poisoned".to_string())
                    })?;
                    let mut rec = store.get(&task_id).unwrap_or(initial_record);
                    rec.rex_session = spawned.session_id;
                    if spawned.window_id.is_some() {
                        rec.rex_window = spawned.window_id;
                    }
                    if spawned.block_id.is_some() {
                        rec.rex_block = spawned.block_id;
                    }
                    rec.updated_at_secs = Self::now_secs();
                    store.upsert(rec.clone());
                    rec
                };
                if let Err(err) = self.persist_tasks().await {
                    eprintln!("vapord: failed to persist vapor.db after dispatch: {err}");
                }
                self.emit_event(PoolEvent::TaskUpdated(updated.clone()));
                Ok(DispatchResponse { task: updated })
            }
            Err(err) => {
                let failed = {
                    let mut store = self.inner.tasks.write().map_err(|_| {
                        DispatchError::Failed("task store lock poisoned".to_string())
                    })?;
                    let mut rec = store.get(&task_id).unwrap_or(initial_record);
                    rec.state = TaskState::Failed;
                    rec.headline = format!("Dispatch failed: {err}");
                    rec.updated_at_secs = Self::now_secs();
                    store.upsert(rec.clone());
                    rec
                };
                let _ = self.persist_tasks().await;
                self.emit_event(PoolEvent::TaskUpdated(failed));
                Err(DispatchError::Failed(err))
            }
        }
    }

    /// Lists all tracked tasks ordered most-recently-updated first.
    pub fn list_tasks(&self) -> Vec<TaskRecord> {
        self.inner
            .tasks
            .read()
            .map(|store| store.list())
            .unwrap_or_default()
    }

    /// Looks up a tracked task by ID.
    pub fn get_task(&self, id: &str) -> Option<TaskRecord> {
        self.inner.tasks.read().ok().and_then(|store| store.get(id))
    }

    /// Attaches a live `vapor` PTY process and session to a dispatched task.
    pub async fn attach_task(
        &self,
        id: &str,
        req: AttachTaskRequest,
    ) -> io::Result<Option<TaskRecord>> {
        let now = Self::now_secs();
        let active_tier = {
            let ledger = self.inner.ledger.read().await;
            ledger
                .snapshot(now)
                .leases
                .into_iter()
                .find(|l| l.session_id == req.session_id)
                .map(|l| l.tier)
        };
        let updated = {
            let mut store = self
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store lock poisoned"))?;
            store.attach(id, &req, Some(&self.inner.host_id), active_tier, now)
        };

        if let Some(ref task) = updated {
            self.persist_tasks().await?;
            self.emit_event(PoolEvent::TaskUpdated(task.clone()));
        }

        Ok(updated)
    }

    /// Registers a session a person started in their own terminal as a tracked task.
    pub async fn adopt_session(&self, req: AdoptSessionRequest) -> io::Result<TaskRecord> {
        let now = Self::now_secs();
        let active_tier = {
            let ledger = self.inner.ledger.read().await;
            ledger
                .snapshot(now)
                .leases
                .into_iter()
                .find(|l| l.session_id == req.session_id)
                .map(|l| l.tier)
        };
        let task = {
            let mut store = self
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store lock poisoned"))?;
            store.adopt(&req, Some(self.inner.host_id.clone()), active_tier, now)
        };
        self.persist_tasks().await?;
        self.emit_event(PoolEvent::TaskUpdated(task.clone()));
        Ok(task)
    }

    /// Focuses the Rex session/window/block associated with `id`.
    pub async fn focus_task(&self, id: &str) -> Result<Option<FocusTaskResponse>, String> {
        let Some(task) = self.get_task(id) else {
            return Ok(None);
        };
        if task.host_id.as_ref().is_some_and(|id| id != self.host_id()) {
            return Err("focus this session on its owning host".into());
        }
        let rex = Arc::clone(&self.inner.rex_client);
        let resp = crate::blocking::run(move || {
            rex.focus_block(
                &task.rex_session,
                task.rex_window.as_deref(),
                task.rex_block.as_deref(),
            )
        })
        .await
        .map_err(|e| format!("focus task panicked: {e}"))??;

        Ok(Some(resp))
    }

    /// Dismisses (removes) a tracked task from `TaskStore`, persists `vapor.db`,
    /// and broadcasts `PoolEvent::TaskRemoved`.
    pub async fn dismiss_task(&self, id: &str) -> io::Result<bool> {
        let removed = {
            let mut store = self
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store lock poisoned"))?;
            store.remove(id)
        };

        if removed {
            self.persist_tasks().await?;
            self.emit_event(PoolEvent::TaskRemoved {
                task_id: id.to_string(),
            });
        }

        Ok(removed)
    }

    /// Atomically persists the current `TaskStore` to SQLite.
    pub async fn persist_tasks(&self) -> io::Result<()> {
        let _guard = self.inner.tasks_persist_lock.lock().await;
        let state = self.clone();
        crate::blocking::run(move || {
            let db = state.vapor_store()?;
            state
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store poisoned"))?
                .flush(&db, Self::now_secs())
        })
        .await
        .map_err(io::Error::other)?
    }

    pub fn merge_remote_tasks(
        &self,
        db: &VaporStore,
        changes: &[vapor_proto::SyncChange],
    ) -> Result<(), String> {
        let mut tasks = self
            .inner
            .tasks
            .write()
            .map_err(|_| "task cache poisoned")?;
        tasks
            .flush(db, Self::now_secs())
            .map_err(|e| e.to_string())?;
        db.apply_remote_changes(changes, Self::now_secs().saturating_mul(1000))?;
        let mut events = Vec::new();
        for change in changes
            .iter()
            .filter(|ch| ch.namespace == "core" && ch.table == "core_tasks")
        {
            let row = db.get_task(&change.pk)?;
            if row == tasks.get(&change.pk) {
                continue;
            }
            tasks.refresh_synced(&change.pk, row.clone());
            events.push(match row {
                Some(row) => PoolEvent::TaskUpdated(row),
                None => PoolEvent::TaskRemoved {
                    task_id: change.pk.clone(),
                },
            });
        }
        drop(tasks);
        for event in events {
            let _ = self.inner.events.send(event);
        }
        Ok(())
    }

    /// Returns the active plugin registry.
    pub fn plugins(&self) -> &Arc<PluginRegistry> {
        &self.inner.plugins
    }

    /// Lists all discovered plugins as public `PluginInfo` summaries.
    pub fn list_plugins(&self) -> Vec<PluginInfo> {
        self.inner.plugins.list_info()
    }

    /// Returns active declarative routing config summary and routing capability plugins.
    pub fn routing_status(&self) -> RoutingStatus {
        let home = self.effective_home_dir();
        let (config_path, config) = load_routing_config(&home);
        RoutingStatus {
            config_path: config_path.map(|p| p.display().to_string()),
            rule_count: config.rules.len(),
            bucket_count: config.buckets.len(),
            route_dispatch_plugin: self
                .inner
                .plugins
                .active_capability_plugin("route_dispatch"),
            select_account_plugin: self
                .inner
                .plugins
                .active_capability_plugin("select_account"),
        }
    }

    /// Invokes a named hook plugin once with a sample `PoolEvent::Snapshot` payload.
    pub async fn test_plugin(&self, name: &str) -> Result<String, String> {
        let sample = PoolEvent::Snapshot(self.snapshot().await);
        self.inner.plugins.test_plugin(name, &sample).await
    }

    /// Returns the configured persistence file path, if any.
    pub fn state_path(&self) -> Option<&Path> {
        self.inner.state_path.as_deref()
    }

    /// Returns the configured reset-hook shell command, if any.
    pub fn reset_hook(&self) -> Option<&str> {
        self.inner.reset_hook.as_deref()
    }

    /// Captures a point-in-time `PoolSnapshot`.
    pub async fn snapshot(&self) -> PoolSnapshot {
        let mut snapshot = self.inner.ledger.read().await.snapshot(Self::now_secs());
        let mut bags = self
            .entity_facets(
                "account",
                snapshot.accounts.iter().map(|a| a.id.0.clone()).collect(),
            )
            .await;
        for account in &mut snapshot.accounts {
            account.facets = bags.remove(&account.id.0).unwrap_or_default();
        }
        snapshot
    }

    /// Local presentation only; the relay, plugin, persistence and ranking snapshots retain their own scope.
    pub(crate) async fn local_snapshot(&self) -> PoolSnapshot {
        let mut snapshot = self.snapshot().await;
        for account in &mut snapshot.accounts {
            account.facets.remove("vapor-native-login");
            account.facets.remove("vapor-managed-display");
        }
        if let Some(idx) = crate::agy_login::native_index(&snapshot.accounts, self.host_id())
            && let Some(cached) = self
                .inner
                .runtime
                .native_login
                .read()
                .await
                .reading
                .as_ref()
        {
            cached.present(&mut snapshot.accounts[idx]);
        }
        {
            let managed = self.inner.runtime.managed_codex_displays.read().await;
            let displays = self.inner.runtime.native_codex_displays.read().await;
            for row in &mut snapshot.accounts {
                for display in &managed.1 {
                    display.present(row, snapshot.generated_at_secs);
                }
                for display in displays.iter() {
                    display.present(row, snapshot.generated_at_secs);
                }
            }
        }
        let bindings = self.inner.runtime.trail_bindings.read().await;
        for account in &mut snapshot.accounts {
            account.facets.remove("vapor-trail-runway");
            if let Some(row) = bindings
                .get(&account.id)
                .and_then(|b| b.current(account, snapshot.generated_at_secs))
                .and_then(|b| b.runway.as_ref())
                && row["resets_at"]
                    .as_u64()
                    .is_some_and(|reset| reset > snapshot.generated_at_secs)
            {
                account
                    .facets
                    .insert("vapor-trail-runway".into(), row.clone());
            }
        }
        snapshot
    }

    async fn populate_account_facets(&self, account: &mut AccountRecord) {
        let mut facets = self
            .entity_facets("account", vec![account.id.0.clone()])
            .await;
        account.facets = facets.remove(&account.id.0).unwrap_or_default();
    }

    pub(crate) async fn populate_event_facets(&self, event: &mut PoolEvent) {
        if let PoolEvent::AccountUpdated(account) = event {
            self.populate_account_facets(account).await;
        }
    }

    async fn entity_facets(
        &self,
        kind: &'static str,
        ids: Vec<String>,
    ) -> std::collections::BTreeMap<String, vapor_store::facets::FacetBag> {
        if ids.is_empty() {
            return Default::default();
        }
        let state = self.clone();
        crate::blocking::run(move || {
            let db = state.vapor_store().map_err(|e| e.to_string())?;
            db.record_facets(kind, ids.iter())
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
    }

    /// Inserts or updates an account, persists state, and broadcasts `PoolEvent::AccountUpdated`.
    ///
    /// If `earned_reset_available` is true on the account's usage snapshot, also triggers
    /// `trigger_reset_hook` (broadcasting `PoolEvent::ResetEligible` and spawning the hook if set).
    pub async fn upsert_account(&self, mut account: AccountRecord) -> io::Result<AccountRecord> {
        // Full account edits may contain a stale view; only the scoped facet endpoint owns this map.
        account.facets.clear();
        let account_id = account.id.clone();
        let mut stored = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.upsert_account(account);
            ledger
                .get_account(&account_id)
                .cloned()
                .expect("account was just upserted")
        };

        self.persist().await?;
        self.populate_account_facets(&mut stored).await;
        self.emit_event(PoolEvent::AccountUpdated(stored.clone()));

        if stored
            .usage
            .as_ref()
            .is_some_and(|u| u.earned_reset_available)
        {
            self.trigger_reset_hook(stored.id.clone(), stored.provider, None);
        }

        Ok(stored)
    }

    /// Discovers local accounts, preserves existing enrollment metadata and owner holds,
    /// and refreshes availability for provider-managed seats. Local display information is
    /// confined to memory. Durable changes are persisted and broadcast before returning.
    pub async fn import_local_accounts(&self) -> io::Result<ImportAccountsResponse> {
        let home = self.effective_home_dir();
        self.import_local_accounts_from_home(&home).await
    }

    /// Like [`Self::import_local_accounts`], using an explicit `home_dir`.
    pub async fn import_local_accounts_from_home(
        &self,
        home_dir: &Path,
    ) -> io::Result<ImportAccountsResponse> {
        let (response, changed) = self
            .reconcile_local_accounts(home_dir, vapor_providers::onboarding::Reconcile::Import)
            .await?;
        self.invalidate_native_login().await;
        if (changed
            || response
                .inventory
                .iter()
                .any(|r| r.provider == ProviderKind::Antigravity))
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let state = self.clone();
            spawn_background(async move {
                if let Err(err) = state.probe_local_usage().await {
                    eprintln!("vapord: background probe after account import failed: {err}");
                }
            });
        }
        Ok(response)
    }

    pub(crate) async fn reconcile_local_accounts(
        &self,
        home_dir: &Path,
        scope: vapor_providers::onboarding::Reconcile<'_>,
    ) -> io::Result<(ImportAccountsResponse, bool)> {
        let _import = self.inner.runtime.account_import_lock.lock().await;
        let home = home_dir.to_path_buf();
        let existing = self
            .inner
            .ledger
            .read()
            .await
            .accounts()
            .cloned()
            .collect::<Vec<_>>();
        let discovered = crate::blocking::run(move || {
            vapor_providers::onboarding::discover_local_inventory(&home, &existing)
        })
        .await
        .map_err(io::Error::other)?;
        let applied = {
            let mut ledger = self.inner.ledger.write().await;
            crate::qualification::apply_inventory(discovered, &mut ledger, self, scope)?
        };
        *self.inner.runtime.native_codex_displays.write().await = applied.native_displays;
        *self.inner.runtime.managed_codex_displays.write().await =
            (Self::now_secs(), applied.managed_displays);
        if !applied.changed.is_empty() {
            self.persist().await?;
            for acc in &applied.changed {
                self.emit_event(PoolEvent::AccountUpdated(acc.clone()));
            }
        }
        Ok((applied.response, !applied.changed.is_empty()))
    }

    /// Marks an account as `AccountReadiness::Held { reason }` without clobbering `usage` or
    /// racing with background probes.
    pub async fn hold_account(
        &self,
        account_id: &AccountId,
        reason: String,
    ) -> io::Result<Option<AccountRecord>> {
        let updated = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.set_account_readiness(account_id, AccountReadiness::Held { reason })
        };

        if let Some(ref stored) = updated {
            self.persist().await?;
            self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
        }

        Ok(updated)
    }

    /// Marks an account as `AccountReadiness::Ready` without clobbering `usage` or racing
    /// with background probes.
    pub async fn unhold_account(
        &self,
        account_id: &AccountId,
    ) -> io::Result<Option<AccountRecord>> {
        let updated = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.set_account_readiness(account_id, AccountReadiness::Ready)
        };

        if let Some(ref stored) = updated {
            self.persist().await?;
            self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
        }

        Ok(updated)
    }

    /// Removes an account from the pool ledger (never deleting any profile directory on disk).
    ///
    /// Revokes active leases when `force == true` or returns `Err(RemoveAccountError::ActiveSessions(n))`
    /// if active sessions exist and `force == false`. On success, persists `pool.json`, broadcasts
    /// `PoolEvent::Snapshot`, and returns the number of revoked leases.
    pub async fn remove_account(
        &self,
        account_id: &AccountId,
        force: bool,
    ) -> Result<u32, RemoveAccountStateError> {
        let revoked = {
            let mut ledger = self.inner.ledger.write().await;
            ledger
                .remove_account(account_id, force)
                .map_err(RemoveAccountStateError::Ledger)?
        };

        crate::probe::invalidate_claude_reset_cache(&account_id.0);
        self.persist().await.map_err(RemoveAccountStateError::Io)?;
        let snapshot = self.snapshot().await;
        self.emit_event(PoolEvent::Snapshot(snapshot));

        Ok(revoked.len() as u32)
    }

    pub(crate) async fn invalidate_native_login(&self) {
        self.inner.runtime.native_login.write().await.clear();
    }

    async fn refresh_native_login(&self, accounts: &[AccountRecord], bin: &str, home: &Path) {
        let Some(index) = crate::agy_login::native_index(accounts, self.host_id()) else {
            self.invalidate_native_login().await;
            return;
        };
        let row = &accounts[index];
        let generation = {
            let cache = self.inner.runtime.native_login.read().await;
            if cache.reading.as_ref().is_some_and(|c| c.current(row)) {
                return;
            }
            cache.generation
        };
        let login = crate::agy_login::observe(bin, home).await;
        let mut cache = self.inner.runtime.native_login.write().await;
        if cache.generation == generation {
            cache.reading = Some(crate::agy_login::CachedLogin::new(row, login));
        }
    }

    async fn refresh_managed_display(&self, rows: &[AccountRecord], home: &Path, now: u64) {
        use vapor_providers::{managed_codex, native_codex_display::ManagedCodexDisplay};
        if !rows.iter().any(|r| {
            r.provider == ProviderKind::Codex
                && r.config_dir.is_none()
                && r.id.0.starts_with(managed_codex::PREFIX)
        }) {
            return;
        }
        // An explicit sync owns both the ledger and the declarations. Coalesce polls
        // and skip this read if a sync is about to supply the same current roster.
        let Ok(_import) = self.inner.runtime.account_import_lock.try_lock() else {
            return;
        };
        let stamp = self.inner.runtime.managed_codex_displays.read().await.0;
        if stamp != 0 && stamp <= now && now - stamp < 600 {
            return;
        }
        let home = home.to_owned();
        let displays = crate::blocking::run(move || {
            managed_codex::inventory(&home)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|s| ManagedCodexDisplay::new(&s.profile_key, s.label, now))
                .collect()
        })
        .await
        .unwrap_or_default();
        *self.inner.runtime.managed_codex_displays.write().await = (now, displays);
    }

    /// Probes local usage for all enrolled accounts, upserts updated usage into the ledger,
    /// persists `pool.json`, broadcasts `PoolEvent::AccountUpdated` and `PoolEvent::UsageObserved`
    /// for each updated account, and returns the updated [`PoolSnapshot`].
    pub async fn probe_local_usage(&self) -> io::Result<PoolSnapshot> {
        let home_dir = self.effective_home_dir();
        self.probe_local_usage_with_home(&home_dir).await
    }

    /// Like [`Self::probe_local_usage`], using an explicit `home_dir`.
    pub async fn probe_local_usage_with_home(&self, home_dir: &Path) -> io::Result<PoolSnapshot> {
        let agy_bin = crate::probe::resolve_agy_bin();
        let claude_bin = crate::probe::resolve_claude_bin();
        let codex_bin = crate::probe::resolve_codex_bin();
        self.probe_local_usage_with_home_and_bins(home_dir, &agy_bin, &claude_bin, &codex_bin)
            .await
    }

    /// Like [`Self::probe_local_usage_with_home`], using explicit CLI binary paths (useful for tests).
    pub(crate) async fn probe_local_usage_with_home_and_bins(
        &self,
        home_dir: &Path,
        agy_bin: &str,
        claude_bin: &str,
        codex_bin: &str,
    ) -> io::Result<PoolSnapshot> {
        let _probe_guard = self.inner.probe_lock.lock().await;
        let now = Self::now_secs();
        let accounts = {
            let ledger = self.inner.ledger.read().await;
            ledger.snapshot(now).accounts
        };

        // Profile probes run on this machine. Remote pins cannot identify a local login.
        let accounts: Vec<_> = accounts
            .into_iter()
            .filter(|account| crate::trail::local_enrollment(account, self.host_id()))
            .collect();
        let archive = crate::trail::archive();
        let (updated, (), ()) = tokio::join!(
            crate::probe::probe_observations(
                &accounts,
                home_dir,
                now,
                agy_bin,
                claude_bin,
                codex_bin,
                archive.is_some(),
            ),
            self.refresh_native_login(&accounts, agy_bin, home_dir),
            self.refresh_managed_display(&accounts, home_dir, now)
        );
        let mut bindings = BTreeMap::new();
        let mut needs_seat_comparison = false;
        if !updated.is_empty() {
            let stored_accounts = {
                let mut ledger = self.inner.ledger.write().await;
                let mut stored = Vec::with_capacity(updated.len());
                for (account, identity) in updated {
                    if account.provider == ProviderKind::Codex
                        && account
                            .id
                            .0
                            .starts_with(vapor_providers::managed_codex::PREFIX)
                    {
                        if let Some(mut current) = ledger.get_account(&account.id).cloned()
                            && current.provider == account.provider
                            && current.host_id == account.host_id
                            && current.pinned_host == account.pinned_host
                            && current.config_dir == account.config_dir
                        {
                            if vapor_providers::onboarding::managed_readiness_owned(
                                &current.readiness,
                            ) {
                                if account.readiness == AccountReadiness::Ready
                                    && current.readiness != AccountReadiness::Ready
                                {
                                    // A newly qualified identity may be an alias of an enrolled native or work seat.
                                    needs_seat_comparison = true;
                                } else {
                                    current.readiness = account.readiness;
                                }
                            }
                            current.usage = account.usage;
                            ledger.upsert_account(current.clone());
                            stored.push((current, identity));
                        }
                        continue;
                    }
                    if let Some(current) = ledger.get_account(&account.id)
                        && current.provider == account.provider
                        && current.host_id == account.host_id
                        && current.pinned_host == account.pinned_host
                        && current.config_dir == account.config_dir
                        && let Some(usage) = account.usage
                        && let Some(rec) = ledger.update_account_usage(&account.id, usage)
                    {
                        stored.push((rec, identity));
                    }
                }
                stored
            };

            self.persist().await?;
            for (stored, identity) in stored_accounts {
                if let (Some(path), Some(identity)) = (&archive, identity)
                    && crate::trail::record(path, &stored, &identity).await
                {
                    bindings.insert(
                        stored.id.clone(),
                        crate::trail::Binding {
                            key: identity.key,
                            at: now,
                            runway: None,
                            profile_key: stored.config_dir.as_deref().and_then(|dir| {
                                vapor_providers::trail::profile_key(Path::new(dir))
                            }),
                            profile: stored.config_dir.clone(),
                            provider: stored.provider,
                            originating_host: stored.host_id.clone(),
                            pinned_host: stored.pinned_host.clone(),
                        },
                    );
                }
                self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
                if let Some(usage) = stored.usage.clone() {
                    self.emit_event(PoolEvent::UsageObserved {
                        account_id: stored.id.clone(),
                        provider: stored.provider,
                        usage,
                    });
                }
                if stored
                    .usage
                    .as_ref()
                    .is_some_and(|u| u.earned_reset_available)
                {
                    self.trigger_reset_hook(stored.id.clone(), stored.provider, None);
                }
            }
        }

        if needs_seat_comparison {
            self.reconcile_local_accounts(
                home_dir,
                vapor_providers::onboarding::Reconcile::Enrolled,
            )
            .await?;
        }
        let pending: Vec<_> = bindings
            .iter()
            .map(|(id, b)| (id.clone(), b.key.clone(), b.at))
            .collect();
        *self.inner.runtime.trail_bindings.write().await = bindings;
        if let Some(path) = archive
            && !pending.is_empty()
        {
            use futures_util::{StreamExt, stream};
            let state = self.clone();
            spawn_background(async move {
                stream::iter(pending)
                    .for_each_concurrent(2, |(id, key, at)| {
                        let state = &state;
                        let path = &path;
                        async move {
                            let summary = crate::trail::forecast(path, &key, None, None)
                                .await
                                .as_ref()
                                .and_then(crate::trail::runway);
                            if let Some(current) = state
                                .inner
                                .runtime
                                .trail_bindings
                                .write()
                                .await
                                .get_mut(&id)
                                && current.at == at
                                && current.key == key
                            {
                                current.runway = summary;
                            }
                        }
                    })
                    .await;
            });
        }
        Ok(self.snapshot().await)
    }

    pub(crate) async fn trail_lease_binding(
        &self,
        token: LeaseToken,
    ) -> Option<vapor_proto::TrailLeaseBinding> {
        let now = Self::now_secs();
        let ledger = self.inner.ledger.read().await;
        let lease = ledger.get_lease(token)?;
        if lease.expires_at_secs <= now
            || (&lease.host_id != self.host_id()
                && lease.host_id.0 != local_hostname()
                && lease.host_id.0 != "local")
        {
            return None;
        }
        let account = ledger.get_account(&lease.account_id)?;
        let bindings = self.inner.runtime.trail_bindings.read().await;
        let bound = bindings.get(&account.id)?.current(account, now)?;
        let key = bound.profile_key.as_ref()?;
        let leases = self.inner.runtime.trail_leases.read().await;
        let (initial_profile, initial_account) = leases.get(&token)?;
        if initial_profile != key || initial_account != &bound.key {
            return None;
        }
        Some(vapor_proto::TrailLeaseBinding {
            daemon_host: self.host_id().clone(),
            profile_key: key.clone(),
            account: bound.key.clone(),
            provider: account.provider,
            session_id: lease.session_id.clone(),
            acquired_at: lease.acquired_at_secs,
            observed_at: bound.at,
        })
    }

    /// Read-only task budget comparison for standard-tier, text-only work on this host.
    pub(crate) async fn trail_advice(
        &self,
        kind: ProviderKind,
        fuel: f64,
        model: Option<&str>,
    ) -> serde_json::Value {
        let now = Self::now_secs();
        let accounts = self.snapshot().await.accounts;
        let bindings = self.inner.runtime.trail_bindings.read().await.clone();
        crate::trail::advise(&accounts, &bindings, self.host_id(), kind, now, fuel, model).await
    }

    /// Attempts to claim an earned reset for `account_id` via native Codex RPC or a
    /// configured capability plugin (`claim_reset:<provider>`).
    pub async fn claim_reset(&self, account_id: &AccountId) -> io::Result<ClaimResetResponse> {
        let account = {
            let ledger = self.inner.ledger.read().await;
            ledger.get_account(account_id).cloned()
        };

        let Some(account) = account else {
            let inferred_provider = if account_id.0.starts_with("codex:") {
                ProviderKind::Codex
            } else if account_id.0.starts_with("antigravity:") {
                ProviderKind::Antigravity
            } else {
                ProviderKind::Claude
            };
            return Ok(ClaimResetResponse {
                account_id: account_id.clone(),
                provider: inferred_provider,
                status: ClaimResetStatus::Unavailable,
                reason: Some(format!("account '{}' not found", account_id.0)),
                claim_url: None,
                source: "none".to_string(),
            });
        };

        if account.provider == ProviderKind::Codex {
            let owner_home = default_home_dir();
            let profile = account
                .config_dir
                .as_ref()
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
                .unwrap_or_else(|| owner_home.join(".codex"));
            if account
                .id
                .0
                .starts_with(vapor_providers::managed_codex::PREFIX)
                || vapor_providers::managed_codex::owns_profile(&owner_home, &profile)
            {
                return Ok(ClaimResetResponse {
                    account_id: account_id.clone(),
                    provider: account.provider,
                    status: ClaimResetStatus::Unavailable,
                    reason: Some("This account's reset is managed by Diocles".into()),
                    claim_url: None,
                    source: "diocles".into(),
                });
            }
            let codex_bin = crate::probe::resolve_codex_bin();
            let config_dir = account.config_dir.as_deref().map(PathBuf::from);
            let state_dir = self
                .inner
                .state_path
                .as_deref()
                .and_then(Path::parent)
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| default_home_dir().join(".config").join("vapor"));
            let journal_path = state_dir.join("codex-resets.json");
            let account_id_str = account.id.0.clone();
            let now = Self::now_secs();

            let outcome = crate::blocking::run(move || {
                vapor_providers::codex_rpc::claim_codex_reset_sync(
                    &codex_bin,
                    config_dir.as_deref(),
                    &account_id_str,
                    &journal_path,
                    now,
                    CODEX_CLAIM_TIMEOUT,
                )
            })
            .await
            .map_err(io::Error::other)?;

            match outcome {
                Ok(claim) => {
                    if claim.status == ClaimResetStatus::Restored {
                        let stored = {
                            let mut ledger = self.inner.ledger.write().await;
                            let mut updated = ledger
                                .get_account(&account.id)
                                .cloned()
                                .unwrap_or_else(|| account.clone());
                            if let Some(usage) = claim.updated_usage {
                                updated.usage = Some(usage);
                            }
                            updated.readiness = AccountReadiness::Ready;
                            ledger.upsert_account(updated);
                            ledger
                                .get_account(&account.id)
                                .cloned()
                                .expect("account was just upserted")
                        };

                        self.persist().await?;
                        self.emit_event(PoolEvent::AccountUpdated(stored.clone()));
                        if let Some(usage) = stored.usage.clone() {
                            self.emit_event(PoolEvent::UsageObserved {
                                account_id: stored.id.clone(),
                                provider: stored.provider,
                                usage,
                            });
                        }
                    }

                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: claim.status,
                        reason: claim.reason,
                        claim_url: None,
                        source: "native:codex".to_string(),
                    });
                }
                Err(err) => {
                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: ClaimResetStatus::NotClaimed,
                        reason: Some(err),
                        claim_url: None,
                        source: "native:codex".to_string(),
                    });
                }
            }
        }

        let capability = format!("claim_reset:{}", account.provider.as_str());
        let has_runnable_plugin = self
            .inner
            .plugins
            .capability_provider(&capability)
            .is_some_and(|manifest| {
                manifest
                    .command
                    .first()
                    .is_some_and(|bin| !bin.starts_with('/') || Path::new(bin).exists())
            });

        if has_runnable_plugin
            && let Some(manifest) = self.inner.plugins.capability_provider(&capability)
        {
            let plugin_name = manifest.name.clone();
            let request = PluginActionRequest::ClaimReset {
                idempotency_key: format!("claim-{}-{}", account.id.0, Self::now_secs()),
                account: account.clone(),
                claim_url: None,
            };

            match self
                .inner
                .plugins
                .invoke_action(&capability, &request)
                .await
            {
                Ok((resolved_name, resp)) => {
                    if resp.status == ClaimResetStatus::Submitted {
                        crate::probe::invalidate_claude_reset_cache(&account.id.0);
                        let state = self.clone();
                        spawn_background(async move {
                            if let Err(err) = state.probe_local_usage().await {
                                eprintln!(
                                    "vapord: follow-up probe after claim_reset failed: {err}"
                                );
                            }
                        });
                    }
                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: resp.status,
                        reason: resp.reason,
                        claim_url: resp.claim_url,
                        source: format!("plugin:{resolved_name}"),
                    });
                }
                Err(err) => {
                    return Ok(ClaimResetResponse {
                        account_id: account.id,
                        provider: account.provider,
                        status: ClaimResetStatus::NotClaimed,
                        reason: Some(err),
                        claim_url: None,
                        source: format!("plugin:{plugin_name}"),
                    });
                }
            }
        }

        if account.provider == ProviderKind::Claude {
            let browser_url = vapor_providers::claude_reset::resolve_browser_url();
            let browser_token = vapor_providers::claude_reset::resolve_browser_token();
            let state_dir = self
                .inner
                .state_path
                .as_deref()
                .and_then(Path::parent)
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| default_home_dir().join(".config").join("vapor"));
            let journal_path = state_dir.join("claude-resets.json");
            let account_id_str = account.id.0.clone();
            let expected_email = crate::probe::account_email_hint(&account).map(str::to_string);
            let now = Self::now_secs();
            let window_key = account
                .usage
                .as_ref()
                .and_then(|u| u.weekly.as_ref())
                .and_then(|w| w.resets_at_secs)
                .map(|ts| ts.to_string())
                .unwrap_or_else(|| (now / 86_400).to_string());

            let outcome = crate::blocking::run(move || {
                vapor_providers::claude_reset::claim_claude_reset_via_browser(
                    &browser_url,
                    browser_token.as_deref(),
                    &account_id_str,
                    expected_email.as_deref(),
                    &window_key,
                    &journal_path,
                    now,
                    Duration::from_secs(30),
                )
            })
            .await
            .map_err(io::Error::other)?;

            crate::probe::invalidate_claude_reset_cache(&account.id.0);
            if outcome.status == ClaimResetStatus::Submitted {
                let state = self.clone();
                spawn_background(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if let Err(err) = state.probe_local_usage().await {
                        eprintln!(
                            "vapord: follow-up probe after claude browser claim_reset failed: {err}"
                        );
                    }
                });
            }

            return Ok(ClaimResetResponse {
                account_id: account.id,
                provider: account.provider,
                status: outcome.status,
                reason: outcome.reason,
                claim_url: outcome.claim_url,
                source: "native:claude-browser".to_string(),
            });
        }

        Ok(ClaimResetResponse {
            account_id: account.id,
            provider: account.provider,
            status: ClaimResetStatus::Unavailable,
            reason: Some(format!(
                "no claim_reset handler configured for provider '{}'",
                account.provider.as_str()
            )),
            claim_url: None,
            source: "none".to_string(),
        })
    }

    /// Attempts to acquire a lease matching `req`, persisting and broadcasting on success.
    pub async fn acquire_lease(&self, req: AcquireLeaseRequest) -> io::Result<Option<Lease>> {
        let preferred_account = if self
            .inner
            .plugins
            .active_capability_plugin("select_account")
            .is_some()
        {
            let accounts = self.snapshot().await.accounts;
            let plugin_req = SelectAccountPluginRequest {
                action: "select_account",
                request: &req,
                accounts: &accounts,
            };
            match self
                .inner
                .plugins
                .invoke_json_action::<_, SelectAccountPluginResponse>(
                    "select_account",
                    &plugin_req,
                    Some(SELECT_ACCOUNT_PLUGIN_TIMEOUT),
                )
                .await
            {
                Some(Ok((_, resp))) => resp
                    .account_id
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .map(AccountId),
                Some(Err(err)) => {
                    eprintln!(
                        "vapord: select_account plugin failed (failing open to default ranking): {err}"
                    );
                    None
                }
                None => None,
            }
        } else {
            None
        };

        let now = Self::now_secs();
        let lease = {
            let mut ledger = self.inner.ledger.write().await;
            let acquired = ledger.acquire_with_preferred(
                &req,
                now,
                &self.inner.policy,
                preferred_account.as_ref(),
            );
            // Keep attribution anchored to the profile and native payer at lease acquisition.
            if let Some(lease) = &acquired
                && let Some(account) = ledger.get_account(&lease.account_id)
                && let Some(binding) = self
                    .inner
                    .runtime
                    .trail_bindings
                    .read()
                    .await
                    .get(&account.id)
                && binding.current(account, now).is_some()
                && let Some(key) = &binding.profile_key
            {
                self.inner
                    .runtime
                    .trail_leases
                    .write()
                    .await
                    .insert(lease.token, (key.clone(), binding.key.clone()));
            }
            acquired
        };

        if let Some(ref lease) = lease {
            self.persist().await?;
            self.emit_event(PoolEvent::LeaseAcquired(lease.clone()));
        }

        Ok(lease)
    }

    /// Renews a live, non-expired lease until `now + ttl_secs`.
    pub async fn renew_lease(&self, token: LeaseToken, ttl_secs: u64) -> io::Result<bool> {
        let now = Self::now_secs();
        let renewed = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.renew(token, now, ttl_secs)
        };

        if renewed {
            self.persist().await?;
        }

        Ok(renewed)
    }

    /// Releases a live lease by fencing token, persisting and broadcasting on success.
    pub async fn release_lease(&self, token: LeaseToken) -> io::Result<bool> {
        let released = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.release(token)
        };

        if let Some(lease) = released {
            self.inner.runtime.trail_leases.write().await.remove(&token);
            self.persist().await?;
            self.emit_event(PoolEvent::LeaseReleased {
                token: lease.token,
                session_id: lease.session_id,
            });
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// Records and broadcasts a committed handoff receipt.
    pub fn commit_handoff(&self, receipt: HandoffReceipt) {
        self.emit_event(PoolEvent::HandoffCommitted(receipt));
    }

    /// Expires all leases whose `expires_at_secs <= now_secs`, persisting and broadcasting
    /// `PoolEvent::LeaseReleased` for each expired lease.
    pub async fn reap_expired(&self) -> io::Result<Vec<Lease>> {
        let now = Self::now_secs();
        let expired = {
            let mut ledger = self.inner.ledger.write().await;
            ledger.expire_stale(now)
        };

        if !expired.is_empty() {
            {
                let mut active = self.inner.runtime.trail_leases.write().await;
                for lease in &expired {
                    active.remove(&lease.token);
                }
            }
            self.persist().await?;
            for lease in &expired {
                self.emit_event(PoolEvent::LeaseReleased {
                    token: lease.token,
                    session_id: lease.session_id.clone(),
                });
            }
        }

        Ok(expired)
    }

    /// Settles tasks whose wrapper process is gone without having reported an exit (killed,
    /// crashed, terminal closed), so they never show as working or waiting forever.
    pub async fn reap_dead_tasks(&self) -> io::Result<usize> {
        self.settle_tasks_where(|_, pid| !process_is_alive(pid))
            .await
    }

    /// Settles tasks whose process id now belongs to a process that started after the task
    /// was last heard from. A machine restart ends every session without a word and hands
    /// their numbers to new processes, which the liveness sweep would take for the
    /// sessions still running. Run once when the daemon starts, before it serves.
    pub async fn reap_reused_pids(&self) -> io::Result<usize> {
        let now = Self::now_secs();
        self.settle_tasks_where(|task, pid| {
            process_age_secs(pid)
                .is_some_and(|age| started_after_task(age, task.updated_at_secs, now))
        })
        .await
    }

    /// Shortens the pause between automatic renames, so tests need not wait for it.
    #[doc(hidden)]
    pub fn set_auto_rename_interval_for_test(&self, interval: Duration) {
        self.inner
            .runtime
            .auto_rename_interval_ms
            .store(interval.as_millis() as u64, Ordering::Relaxed);
    }

    /// Makes a task look as if it was last heard from `secs_ago` seconds ago.
    #[doc(hidden)]
    pub fn backdate_task_for_test(&self, session_id: &vapor_proto::SessionId, secs_ago: u64) {
        let mut store = self.inner.tasks.write().expect("task store lock");
        if let Some(mut task) = store
            .list()
            .into_iter()
            .find(|t| t.session_id.as_ref() == Some(session_id))
        {
            task.updated_at_secs = task.updated_at_secs.saturating_sub(secs_ago);
            store.upsert(task);
        }
    }

    /// Settles every unfinished task with a watched process for which `gone` holds.
    async fn settle_tasks_where(
        &self,
        gone: impl Fn(&TaskRecord, u32) -> bool,
    ) -> io::Result<usize> {
        let now = Self::now_secs();
        let lost: Vec<TaskRecord> = {
            let mut store = self
                .inner
                .tasks
                .write()
                .map_err(|_| io::Error::other("task store lock poisoned"))?;
            let dead: Vec<vapor_proto::SessionId> = store
                .list()
                .into_iter()
                .filter(|t| !matches!(t.state, TaskState::Exited | TaskState::Failed))
                .filter(|t| t.host_id.as_ref().is_none_or(|id| id == self.host_id()))
                .filter(|t| t.pid.is_some_and(|pid| gone(t, pid)))
                .filter_map(|t| t.session_id)
                .collect();
            dead.iter()
                .filter_map(|session_id| store.session_lost(session_id, now))
                .collect()
        };
        if lost.is_empty() {
            return Ok(0);
        }
        let count = lost.len();
        for task in lost {
            let event = if task.origin == TaskOrigin::Terminal {
                PoolEvent::TaskRemoved { task_id: task.id }
            } else {
                PoolEvent::TaskUpdated(task)
            };
            self.publish(event);
        }
        self.persist_tasks().await?;
        Ok(count)
    }

    /// Spawns the background lease reaper task that periodically expires stale leases.
    pub fn spawn_reaper(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let state = self.clone();
        spawn_background(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick at t=0.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(err) = state.reap_expired().await {
                    eprintln!("vapord: failed to persist after reaping expired leases: {err}");
                }
                if let Err(err) = state.reap_dead_tasks().await {
                    eprintln!("vapord: failed to settle tasks of dead sessions: {err}");
                }
            }
        })
    }

    /// Spawns the background usage prober task that periodically probes local accounts.
    pub fn spawn_prober(&self, interval: Duration) -> tokio::task::JoinHandle<()> {
        let state = self.clone();
        spawn_background(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick at t=0.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(err) = state.probe_local_usage().await {
                    eprintln!("vapord: background usage probe failed: {err}");
                }
            }
        })
    }

    /// Broadcasts `PoolEvent::ResetEligible` and, if `reset_hook` is configured, spawns it
    /// asynchronously with `VAPOR_ACCOUNT_ID`, `VAPOR_PROVIDER`, and `VAPOR_CLAIM_URL`.
    pub fn trigger_reset_hook(
        &self,
        account_id: AccountId,
        provider: ProviderKind,
        claim_url: Option<String>,
    ) {
        self.emit_event(PoolEvent::ResetEligible {
            account_id: account_id.clone(),
            provider,
            claim_url: claim_url.clone(),
        });

        let Some(cmd) = self.inner.reset_hook.clone() else {
            return;
        };

        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }

        spawn_background(async move {
            #[cfg(unix)]
            let mut command = {
                let mut c = tokio::process::Command::new("sh");
                c.arg("-c").arg(&cmd);
                c
            };
            #[cfg(not(unix))]
            let mut command = {
                let mut c = tokio::process::Command::new("cmd");
                c.arg("/C").arg(&cmd);
                c
            };

            command
                .env("VAPOR_ACCOUNT_ID", &account_id.0)
                .env("VAPOR_PROVIDER", provider.as_str())
                .env("VAPOR_CLAIM_URL", claim_url.as_deref().unwrap_or(""));

            match command.status().await {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    eprintln!(
                        "vapord: reset hook exited with {status} for account {}",
                        account_id.0
                    );
                }
                Err(err) => {
                    eprintln!(
                        "vapord: failed to execute reset hook for account {}: {err}",
                        account_id.0
                    );
                }
            }
        });
    }

    /// Atomically persists the current `PoolSnapshot` to `state_path` via temp-file + rename.
    pub async fn persist(&self) -> io::Result<()> {
        let Some(path) = self.inner.state_path.clone() else {
            return Ok(());
        };
        let _guard = self.inner.persist_lock.lock().await;
        let snapshot = self.snapshot().await;
        crate::blocking::run(move || save_snapshot_atomic(&path, &snapshot))
            .await
            .map_err(io::Error::other)?
    }
}

/// Loads a `PoolSnapshot` from a JSON file on disk.
pub fn load_snapshot(path: &Path) -> io::Result<PoolSnapshot> {
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// Writes `snapshot` as pretty JSON to a temporary file in the same directory and atomically renames it.
pub fn save_snapshot_atomic(path: &Path, snapshot: &PoolSnapshot) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let payload = serde_json::to_vec_pretty(snapshot)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let (tmp_path, mut file) =
        vapor_providers::stage::create_private_temp_file(parent, ".vapor-pool")?;
    let write_res = (|| -> io::Result<()> {
        file.write_all(&payload)?;
        file.sync_all()
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(())
}

struct ScannedProject {
    info: ProjectInfo,
    mtime: SystemTime,
}

/// Returns the latest modification time across `repo_dir`, `.git/HEAD`, and `.git/index`.
fn repo_latest_mtime(repo_dir: &Path) -> SystemTime {
    let git_dir = repo_dir.join(".git");
    let candidates = [repo_dir, &git_dir.join("HEAD"), &git_dir.join("index")];
    candidates
        .into_iter()
        .filter_map(|p| std::fs::metadata(p).ok()?.modified().ok())
        .max()
        .unwrap_or(UNIX_EPOCH)
}

/// For a linked git worktree (`.git` is a file pointing into `<repo>/.git/worktrees/<name>`),
/// returns the directory name of the repository it belongs to.
fn worktree_parent_name(dir: &Path) -> Option<String> {
    let dot_git = dir.join(".git");
    if !dot_git.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    let (repo, _) = gitdir.split_once("/.git/worktrees/")?;
    let name = Path::new(repo).file_name()?.to_str()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// Scans immediate git repositories under `<home>/src`, bounded to `MAX_SCANNED_PROJECTS`.
fn scan_src_git_repos(home: &Path, host_id: &HostId) -> Vec<ScannedProject> {
    let src_dir = home.join("src");
    let Ok(entries) = std::fs::read_dir(&src_dir) else {
        return Vec::new();
    };
    let mut projects = Vec::new();
    for entry in entries.flatten().take(MAX_SCANNED_PROJECTS * 2) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join(".git").exists() {
            continue;
        }
        let Some(name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty() && !s.starts_with('.'))
        else {
            continue;
        };
        let mtime = repo_latest_mtime(&path);
        projects.push(ScannedProject {
            info: ProjectInfo {
                facets: Default::default(),
                facet_id: String::new(),
                name: name.to_string(),
                path: path.to_string_lossy().into_owned(),
                active_rex_session: false,
                host_id: Some(host_id.clone()),
                worktree_of: worktree_parent_name(&path),
            },
            mtime,
        });
        if projects.len() >= MAX_SCANNED_PROJECTS {
            break;
        }
    }
    projects
}

/// Merges scanned `~/src` repositories with open Rex sessions, deduplicating by lowercased name,
/// and sorts by `(active_rex_session desc, repositories before worktrees, mtime desc, name asc)`
/// so short-lived worktrees never crowd real repositories out of the capped list.
fn merge_projects_with_rex(
    scanned: Vec<ScannedProject>,
    sessions: &[RexSessionInfo],
    host_id: &HostId,
) -> Vec<ProjectInfo> {
    let mut by_name: BTreeMap<String, ScannedProject> = BTreeMap::new();
    for proj in scanned {
        by_name.insert(proj.info.name.to_ascii_lowercase(), proj);
    }

    for sess in sessions {
        let label_key = sess.label.to_ascii_lowercase();
        let cwd_base_key = sess
            .cwd
            .as_deref()
            .and_then(|c| Path::new(c).file_name().and_then(|n| n.to_str()))
            .map(str::to_ascii_lowercase);

        if let Some(existing) = by_name.get_mut(&label_key) {
            existing.info.active_rex_session = true;
            continue;
        }
        if let Some(ref base_key) = cwd_base_key
            && let Some(existing) = by_name.get_mut(base_key)
        {
            existing.info.active_rex_session = true;
            continue;
        }

        if let Some(cwd) = sess.cwd.as_deref().filter(|c| !c.trim().is_empty()) {
            let mtime = repo_latest_mtime(Path::new(cwd));
            by_name.insert(
                label_key,
                ScannedProject {
                    info: ProjectInfo {
                        facets: Default::default(),
                        facet_id: String::new(),
                        name: sess.label.clone(),
                        path: cwd.to_string(),
                        active_rex_session: true,
                        host_id: Some(host_id.clone()),
                        worktree_of: worktree_parent_name(Path::new(cwd)),
                    },
                    mtime,
                },
            );
        }
    }

    let mut out: Vec<ScannedProject> = by_name.into_values().collect();
    out.sort_by(|a, b| {
        b.info
            .active_rex_session
            .cmp(&a.info.active_rex_session)
            .then_with(|| {
                a.info
                    .worktree_of
                    .is_some()
                    .cmp(&b.info.worktree_of.is_some())
            })
            .then_with(|| b.mtime.cmp(&a.mtime))
            .then_with(|| {
                a.info
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.info.name.to_ascii_lowercase())
            })
    });
    out.into_iter().map(|p| p.info).collect()
}

/// Caps the listed projects to `MAX_LISTED_PROJECTS`, always retaining all active Rex sessions.
fn cap_listed_projects(mut projects: Vec<ProjectInfo>) -> Vec<ProjectInfo> {
    let active_count = projects.iter().filter(|p| p.active_rex_session).count();
    projects.truncate(active_count.max(MAX_LISTED_PROJECTS));
    projects
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn managed_directory_label_is_private_across_import_snapshot_probe_and_events() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        use vapor_providers::onboarding::{LocalAccountInventory, ManagedCandidate};
        let fixture = tempfile::tempdir().unwrap();
        let home = fixture.path().to_path_buf();
        let path = home.join("pool.json");
        let state = DaemonState::new(Default::default(), Some(path.clone()), None)
            .with_home_dir(home.clone());
        let mut events = state.subscribe();
        let label = "synthetic-owner@example.test";
        let mut inventory = LocalAccountInventory::default();
        inventory.add_managed(ManagedCandidate {
            profile_key: "a".repeat(64),
            label: label.into(),
            ready: true,
            reason: "ready".into(),
            identity: None,
        });
        let applied = inventory.apply(&mut PoolLedger::new());
        assert!(
            !serde_json::to_string(&applied.response)
                .unwrap()
                .contains(label)
        );
        state
            .upsert_account(applied.changed[0].clone())
            .await
            .unwrap();
        *state.inner.runtime.managed_codex_displays.write().await =
            (DaemonState::now_secs(), applied.managed_displays);
        assert!(
            !serde_json::to_string(&events.recv().await.unwrap())
                .unwrap()
                .contains(label)
        );
        assert!(!std::fs::read_to_string(&path).unwrap().contains(label));
        for (router, local) in [
            (crate::http::router(state.clone()), true),
            (crate::http::relay_router(state.clone()), false),
        ] {
            for (verb, path) in [("GET", "/v1/snapshot"), ("POST", "/v1/probe")] {
                let res = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(verb)
                            .uri(path)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(res.status(), 200);
                let snap: PoolSnapshot =
                    serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap())
                        .unwrap();
                assert_eq!(
                    snap.accounts[0].label,
                    if local { label } else { "Codex work aaaaaaaa" }
                );
                assert_eq!(
                    snap.accounts[0]
                        .facets
                        .contains_key("vapor-managed-display"),
                    local
                );
            }
        }
        let mut custom = applied.changed[0].clone();
        custom.label = "Operator nickname".into();
        state.upsert_account(custom).await.unwrap();
        let direct = state.local_snapshot().await;
        assert_eq!(direct.accounts[0].label, "Operator nickname");
        assert!(
            !direct.accounts[0]
                .facets
                .contains_key("vapor-managed-display")
        );
    }

    #[tokio::test]
    async fn measured_runway_is_visible_only_in_direct_local_snapshots() {
        use axum::{
            body::{Body, to_bytes},
            http::Request,
        };
        use tower::ServiceExt;
        let state = DaemonState::new(Default::default(), None, None);
        let now = DaemonState::now_secs();
        let account: AccountRecord = serde_json::from_value(serde_json::json!({
            "id":"fixture", "provider":"codex", "label":"Test", "readiness":"ready",
            "active_sessions":0,"active_frontier_sessions":0,"supports_images":true,
            "usage":{"observed_at_secs":now,"groups":[],"earned_reset_available":false}
        }))
        .unwrap();
        state.upsert_account(account.clone()).await.unwrap();
        let measured = serde_json::json!({"bucket":"primary","resets_at":now+3600,"samples":4,"status":"reset_first"});
        state.inner.runtime.trail_bindings.write().await.insert(
            account.id,
            crate::trail::Binding {
                key: "fixture".into(),
                at: now,
                profile: None,
                profile_key: None,
                provider: account.provider,
                originating_host: None,
                pinned_host: None,
                runway: Some(measured.clone()),
            },
        );
        for (router, local) in [
            (crate::http::router(state.clone()), true),
            (crate::http::relay_router(state), false),
        ] {
            for path in ["/v1/snapshot", "/v1/pool/snapshot"] {
                let response = router
                    .clone()
                    .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                assert_eq!(response.status(), 200);
                let snapshot: PoolSnapshot =
                    serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap())
                        .unwrap();
                assert_eq!(
                    snapshot.accounts[0].facets.get("vapor-trail-runway"),
                    local.then_some(&measured)
                );
            }
        }
    }

    #[test]
    fn elapsed_times_from_ps_are_read_in_all_their_shapes() {
        assert_eq!(parse_elapsed("00:07"), Some(7));
        assert_eq!(parse_elapsed("  12:34\n"), Some(754));
        assert_eq!(parse_elapsed("01:02:03"), Some(3723));
        assert_eq!(
            parse_elapsed("3-04:05:06"),
            Some(3 * 86_400 + 4 * 3600 + 5 * 60 + 6)
        );
        for junk in ["", "7", "aa:bb", "1:2:3:4", "00:99", "-00:01", "1-"] {
            assert_eq!(parse_elapsed(junk), None, "{junk:?}");
        }
    }

    #[test]
    fn only_a_process_younger_than_the_tasks_last_word_counts_as_a_newcomer() {
        let now = 1_000_000;
        // Running for an hour, task heard from a minute ago: the wrapper itself.
        assert!(!started_after_task(3600, now - 60, now));
        // Started within the slack of the last report: not enough to say.
        assert!(!started_after_task(30, now - 100, now));
        // Started ten minutes ago, task silent for a day: somebody else's process.
        assert!(started_after_task(600, now - 86_400, now));
        assert!(!started_after_task(u64::MAX, 0, now));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delayed_icon_preserves_a_newer_session_facet_without_storing_stale_bytes() {
        use axum::{Json, Router, routing::post};
        use base64::Engine;
        use tokio::sync::Notify;
        let root = std::path::Path::new("/tmp").join(format!("vapor-art-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let socket_dir = root.join(".local/state/vapor");
        std::fs::create_dir_all(&socket_dir).unwrap();
        let state = DaemonState::new(Default::default(), None, None).with_home_dir(root.clone());
        let task:TaskRecord=serde_json::from_value(serde_json::json!({"id":"art","prompt":"fixture","title":"Example","provider":"codex","cwd":"project","project":"project","rex_session":"test","state":"working","headline":"Test","created_at_secs":1,"updated_at_secs":1})).unwrap();
        state.inner.tasks.write().unwrap().upsert(task.clone());
        state
            .inner
            .runtime
            .naming
            .lock()
            .unwrap()
            .entry(task.id.clone())
            .or_default()
            .art_generation = 1;
        let started = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        let image =
            vapor_app_core::generate_procedural_icon_png("stale fixture", None, 128).unwrap();
        let result = serde_json::json!({"sha256":image.sha256,"width":128,"height":128,"generator":"delayed fixture","png_base64":base64::engine::general_purpose::STANDARD.encode(image.png_bytes)});
        let (received, answered) = (started.clone(), resume.clone());
        let service = Router::new().route(
            "/v1/ml/icon",
            post(move || async move {
                received.notify_one();
                answered.notified().await;
                Json(result)
            }),
        );
        let listener = tokio::net::UnixListener::bind(socket_dir.join("ml.sock")).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
        let pending_state = state.clone();
        let original = task.clone();
        let pending =
            tokio::spawn(async move { pending_state.update_art(original, true, 1).await });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let replacement = serde_json::json!({"fallback_glyph":"X","accent_hex":"#123456"});
        let mut updated = task.clone();
        updated
            .facets
            .insert("session-art".into(), replacement.clone());
        state.inner.tasks.write().unwrap().upsert(updated);
        resume.notify_one();
        pending.await.unwrap();
        assert_eq!(
            state.get_task(&task.id).unwrap().facets["session-art"],
            replacement
        );
        assert!(
            state
                .vapor_store()
                .unwrap()
                .get_blob(&image.sha256)
                .unwrap()
                .is_none()
        );
        server.abort();
        std::fs::remove_dir_all(root).unwrap();
    }

    fn unique_test_dir(label: &str) -> PathBuf {
        let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "vapord-state-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    #[test]
    fn pool_snapshot_is_private_on_creation_and_replacement() {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_test_dir("pool-permissions");
        let path = dir.join("pool.json");
        let snapshot = PoolSnapshot::default();
        save_snapshot_atomic(&path, &snapshot).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let update = PoolSnapshot {
            generated_at_secs: 42,
            ..snapshot
        };
        save_snapshot_atomic(&path, &update).unwrap();
        assert_eq!(load_snapshot(&path).unwrap(), update);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn create_git_repo_with_mtime(
        src_dir: &Path,
        name: &str,
        git_file: &str,
        mtime: SystemTime,
    ) -> PathBuf {
        let repo = src_dir.join(name);
        let git_dir = repo.join(".git");
        std::fs::create_dir_all(&git_dir).unwrap();
        let file = std::fs::File::create(git_dir.join(git_file)).unwrap();
        file.set_modified(mtime).unwrap();
        repo
    }

    #[test]
    fn projects_sort_active_rex_first_then_mtime_desc_then_name_asc() {
        let home = unique_test_dir("recent-projects-sort");
        let src_dir = home.join("src");
        let base = SystemTime::now() + Duration::from_secs(60);

        create_git_repo_with_mtime(
            &src_dir,
            "aaa-stale",
            "HEAD",
            base + Duration::from_secs(10),
        );
        create_git_repo_with_mtime(&src_dir, "mmm-mid", "index", base + Duration::from_secs(20));
        create_git_repo_with_mtime(
            &src_dir,
            "zzz-newest",
            "HEAD",
            base + Duration::from_secs(30),
        );
        let active_repo = create_git_repo_with_mtime(
            &src_dir,
            "bbb-active-old",
            "HEAD",
            base + Duration::from_secs(5),
        );

        let sessions = vec![RexSessionInfo {
            id: "sess-1".to_string(),
            label: "bbb-active-old".to_string(),
            cwd: Some(active_repo.to_string_lossy().into_owned()),
            windows: Vec::new(),
        }];

        let host = HostId("test-host".to_string());
        let scanned = scan_src_git_repos(&home, &host);
        let sorted = cap_listed_projects(merge_projects_with_rex(scanned, &sessions, &host));
        let names: Vec<&str> = sorted.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["bbb-active-old", "zzz-newest", "mmm-mid", "aaa-stale"]
        );
        assert!(sorted[0].active_rex_session);
        assert!(!sorted[1].active_rex_session);

        let _ = std::fs::remove_dir_all(&home);
    }

    /// Regression: the project picker listed dozens of short-lived worktrees as if they
    /// were projects, with nothing to tell them apart and real repositories cut off.
    #[test]
    fn worktrees_name_their_repository_and_sort_after_real_repositories() {
        let home = unique_test_dir("projects-worktrees");
        let src_dir = home.join("src");
        let base = SystemTime::now() + Duration::from_secs(60);

        let repo = create_git_repo_with_mtime(&src_dir, "acme-api", "HEAD", base);
        create_git_repo_with_mtime(
            &src_dir,
            "older-repo",
            "HEAD",
            base - Duration::from_secs(30),
        );
        // A linked worktree: `.git` is a file pointing into the repository, and it is the
        // most recently touched directory of all.
        let worktree = src_dir.join("acme-api-fix-login-1203");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!(
                "gitdir: {}/.git/worktrees/acme-api-fix-login-1203\n",
                repo.display()
            ),
        )
        .unwrap();

        let host = HostId("test-host".to_string());
        let listed = merge_projects_with_rex(scan_src_git_repos(&home, &host), &[], &host);
        let names: Vec<&str> = listed.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["acme-api", "older-repo", "acme-api-fix-login-1203"]
        );
        assert_eq!(listed[0].worktree_of, None);
        assert_eq!(listed[2].worktree_of.as_deref(), Some("acme-api"));

        // A plain `.git` file that is not a worktree link (for example a submodule) is not one.
        let submodule = src_dir.join("vendored");
        std::fs::create_dir_all(&submodule).unwrap();
        std::fs::write(
            submodule.join(".git"),
            "gitdir: ../acme-api/.git/modules/vendored\n",
        )
        .unwrap();
        assert_eq!(worktree_parent_name(&submodule), None);

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn projects_cap_at_25_but_preserve_all_active_rex_sessions() {
        let home = unique_test_dir("recent-projects-cap");
        let src_dir = home.join("src");
        let base = SystemTime::now() + Duration::from_secs(60);

        for i in 0..30u64 {
            create_git_repo_with_mtime(
                &src_dir,
                &format!("repo-{i:02}"),
                "HEAD",
                base + Duration::from_secs(i * 10),
            );
        }

        let host = HostId("test-host".to_string());
        let scanned = scan_src_git_repos(&home, &host);
        let capped = cap_listed_projects(merge_projects_with_rex(scanned, &[], &host));
        assert_eq!(capped.len(), MAX_LISTED_PROJECTS);
        assert_eq!(capped[0].name, "repo-29");
        assert_eq!(capped[24].name, "repo-05");

        // When more than MAX_LISTED_PROJECTS Rex sessions are active, all active ones are kept.
        let sessions: Vec<RexSessionInfo> = (0..27)
            .map(|i| RexSessionInfo {
                id: format!("sess-{i}"),
                label: format!("repo-{i:02}"),
                cwd: Some(
                    src_dir
                        .join(format!("repo-{i:02}"))
                        .to_string_lossy()
                        .into_owned(),
                ),
                windows: Vec::new(),
            })
            .collect();
        let scanned = scan_src_git_repos(&home, &host);
        let capped_active = cap_listed_projects(merge_projects_with_rex(scanned, &sessions, &host));
        assert_eq!(capped_active.len(), 27);
        assert!(capped_active.iter().all(|p| p.active_rex_session));

        let _ = std::fs::remove_dir_all(&home);
    }
}
