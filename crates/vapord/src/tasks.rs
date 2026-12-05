//! In-memory and atomic-JSON-backed `TaskStore` for dispatched Rex tasks.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use vapor_proto::{
    AdoptSessionRequest, AttachTaskRequest, HostId, ModelTier, PoolEvent, SessionActivity,
    SessionId, TaskOrigin, TaskRecord, TaskState,
};

/// Maximum number of recent tasks retained in memory and persisted to `tasks.json`.
pub const MAX_RETAINED_TASKS: usize = 100;

static TASK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Tracks dispatched Rex tasks and updates their lifecycle from `PoolEvent`s.
#[derive(Debug, Default)]
pub struct TaskStore {
    tasks: BTreeMap<String, TaskRecord>,
}

impl TaskStore {
    /// Creates an empty `TaskStore`.
    pub fn new() -> Self {
        Self {
            tasks: BTreeMap::new(),
        }
    }

    /// Loads persisted tasks from `path` if present, or returns an empty `TaskStore` on `NotFound`.
    pub fn load_or_new(path: &Path) -> io::Result<Self> {
        match std::fs::read(path) {
            Ok(bytes) => {
                if bytes.trim_ascii().is_empty() {
                    return Ok(Self::new());
                }
                let records: Vec<TaskRecord> = serde_json::from_slice(&bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
                let mut store = Self::new();
                for record in records {
                    store.upsert(record);
                }
                Ok(store)
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::new()),
            Err(err) => Err(err),
        }
    }

    /// Lists all retained tasks ordered by most recently updated first.
    pub fn list(&self) -> Vec<TaskRecord> {
        let mut out: Vec<TaskRecord> = self.tasks.values().cloned().collect();
        out.sort_by(|a, b| {
            b.updated_at_secs
                .cmp(&a.updated_at_secs)
                .then_with(|| b.created_at_secs.cmp(&a.created_at_secs))
                .then_with(|| a.id.cmp(&b.id))
        });
        out
    }

    /// Looks up a task by ID.
    pub fn get(&self, id: &str) -> Option<TaskRecord> {
        self.tasks.get(id).cloned()
    }

    /// Inserts or replaces a task, enforcing the `MAX_RETAINED_TASKS` retention cap.
    pub fn upsert(&mut self, task: TaskRecord) {
        self.tasks.insert(task.id.clone(), task);
        self.enforce_retention_cap();
    }

    /// Attaches a live PTY process/session/account to an existing task. The wrapper's
    /// process is watched only when it runs on `host`, this daemon's own installation.
    pub fn attach(
        &mut self,
        id: &str,
        req: &AttachTaskRequest,
        host: Option<&HostId>,
        tier: Option<ModelTier>,
        now_secs: u64,
    ) -> Option<TaskRecord> {
        let task = self.tasks.get_mut(id)?;
        // The same session registering again (after an account switch) changes whose
        // process and account it is, not what the task was last doing.
        let registering_again = task.session_id.as_ref() == Some(&req.session_id);
        task.pid = watched_pid(req.pid, req.host_id.as_ref(), host);
        task.session_id = Some(req.session_id.clone());
        task.account_id = Some(req.account_id.clone());
        if let Some(tier) = tier {
            task.tier = Some(tier);
        }
        if let Some(block) = req
            .rex_block
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            task.rex_block = Some(block.to_string());
        }
        if !registering_again {
            task.state = TaskState::Working;
            task.attention = None;
            task.headline = format!("Running on {}", req.account_id.0);
        }
        task.updated_at_secs = now_secs;
        Some(task.clone())
    }

    /// Registers (or refreshes) the task for a session a person started in their own
    /// terminal. Idempotent per session: an account switch re-adopts the same task.
    pub fn adopt(
        &mut self,
        req: &AdoptSessionRequest,
        host_id: Option<HostId>,
        tier: Option<ModelTier>,
        now_secs: u64,
    ) -> TaskRecord {
        let clean = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        if let Some(task) = self
            .tasks
            .values_mut()
            .find(|t| t.session_id.as_ref() == Some(&req.session_id))
        {
            task.pid = watched_pid(req.pid, req.host_id.as_ref(), host_id.as_ref());
            task.account_id = Some(req.account_id.clone());
            task.provider = req.provider;
            if tier.is_some() {
                task.tier = tier;
            }
            if let Some(block) = clean(&req.rex_block) {
                task.rex_block = Some(block);
            }
            task.updated_at_secs = now_secs;
            return task.clone();
        }

        let folder = Path::new(req.cwd.trim_end_matches('/'))
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| req.cwd.clone());
        let task = TaskRecord {
            id: format!("session-{}", req.session_id.0),
            prompt: String::new(),
            title: folder.clone(),
            provider: req.provider,
            cwd: req.cwd.clone(),
            project: folder,
            rex_session: clean(&req.rex_session).unwrap_or_default(),
            rex_window: None,
            rex_block: clean(&req.rex_block),
            account_id: Some(req.account_id.clone()),
            session_id: Some(req.session_id.clone()),
            pid: watched_pid(req.pid, req.host_id.as_ref(), host_id.as_ref()),
            state: TaskState::Working,
            headline: format!("Running on {}", req.account_id.0),
            created_at_secs: now_secs,
            updated_at_secs: now_secs,
            host_id,
            tier,
            model: None,
            attention: None,
            origin: TaskOrigin::Terminal,
            title_pinned: false,
        };
        self.upsert(task.clone());
        task
    }

    /// Settles the task of a session whose wrapper vanished without reporting an exit
    /// (its lease expired). A terminal session is forgotten; a dispatched task is marked
    /// failed so it does not show as working forever. Returns the affected task.
    pub fn session_lost(&mut self, session_id: &SessionId, now_secs: u64) -> Option<TaskRecord> {
        let id = self
            .tasks
            .values()
            .find(|t| {
                t.session_id.as_ref() == Some(session_id)
                    && !matches!(t.state, TaskState::Exited | TaskState::Failed)
            })
            .map(|t| t.id.clone())?;
        let task = self.tasks.get_mut(&id)?;
        task.state = TaskState::Failed;
        task.attention = None;
        task.headline = "Session ended unexpectedly".to_string();
        task.updated_at_secs = now_secs;
        let task = task.clone();
        if task.origin == TaskOrigin::Terminal {
            self.tasks.remove(&id);
        }
        Some(task)
    }

    /// Removes a task by ID, returning `true` if it existed.
    pub fn remove(&mut self, id: &str) -> bool {
        self.tasks.remove(id).is_some()
    }

    /// Applies a `PoolEvent` (`LeaseAcquired`, `SessionStarted`, `LimitHit`, `HandoffCommitted`,
    /// `SessionStatus`, `SessionEnded`) to any matching task (by `session_id`), returning the
    /// updated `TaskRecord` if changed.
    pub fn apply_pool_event(&mut self, event: &PoolEvent, now_secs: u64) -> Option<TaskRecord> {
        match event {
            PoolEvent::LeaseAcquired(lease) => {
                let task = self
                    .tasks
                    .values_mut()
                    .find(|t| t.session_id.as_ref() == Some(&lease.session_id))?;
                task.account_id = Some(lease.account_id.clone());
                task.provider = lease.provider;
                task.tier = Some(lease.tier);
                task.updated_at_secs = lease.acquired_at_secs.max(now_secs);
                Some(task.clone())
            }
            PoolEvent::SessionStarted {
                session_id,
                account_id,
                provider,
                started_at_secs,
                ..
            } => {
                let task = self
                    .tasks
                    .values_mut()
                    .find(|t| t.session_id.as_ref() == Some(session_id))?;
                task.account_id = Some(account_id.clone());
                task.provider = *provider;
                task.state = TaskState::Working;
                task.attention = None;
                task.headline = format!("Running on {}", account_id.0);
                task.updated_at_secs = (*started_at_secs).max(now_secs);
                Some(task.clone())
            }
            PoolEvent::LimitHit {
                session_id, reason, ..
            } => {
                // A limit starts an automatic account switch; the task only needs a person
                // if that switch fails, which the wrapper reports as `SessionStatus`.
                let task = self
                    .tasks
                    .values_mut()
                    .find(|t| t.session_id.as_ref() == Some(session_id))?;
                task.headline = format!("Switching accounts: {reason}");
                task.updated_at_secs = now_secs;
                Some(task.clone())
            }
            PoolEvent::SessionStatus {
                session_id,
                activity,
                attention,
                detail,
            } => {
                let task = self
                    .tasks
                    .values_mut()
                    .find(|t| t.session_id.as_ref() == Some(session_id))?;
                if matches!(task.state, TaskState::Exited | TaskState::Failed) {
                    return None;
                }
                let (state, attention) = match (activity, attention) {
                    (SessionActivity::NeedsYou, Some(attention)) => {
                        (TaskState::Waiting, Some(attention.clone()))
                    }
                    // "Needs you" without a reason is not actionable; show it as idle.
                    (SessionActivity::NeedsYou | SessionActivity::Idle, _) => {
                        (TaskState::Idle, None)
                    }
                    (SessionActivity::Working, _) => (TaskState::Working, None),
                };
                let headline = match (&attention, detail) {
                    (Some(attention), _) => attention.message.clone(),
                    (None, Some(detail)) => detail.clone(),
                    (None, None) => match state {
                        TaskState::Idle => "Ready".to_string(),
                        _ => task.headline.clone(),
                    },
                };
                if task.state == state && task.attention == attention && task.headline == headline {
                    return None;
                }
                task.state = state;
                task.attention = attention;
                task.headline = headline;
                task.updated_at_secs = now_secs;
                Some(task.clone())
            }
            PoolEvent::HandoffCommitted(receipt) => {
                let task = self
                    .tasks
                    .values_mut()
                    .find(|t| t.session_id.as_ref() == Some(&receipt.session_id))?;
                task.account_id = Some(receipt.to_account.clone());
                task.provider = receipt.to_provider;
                task.state = TaskState::Working;
                task.attention = None;
                // Wrappers before 0.4 registered the client's pid, which an account switch
                // replaces, and never registered again; such a pid may also have been
                // loaded from disk after an upgrade. Forget it so the liveness sweep
                // cannot take the old client's death for the session's. Current wrappers
                // register their own pid again right after sending this event.
                task.pid = None;
                task.headline = format!("Continued on {}", receipt.to_account.0);
                task.updated_at_secs = receipt.committed_at_secs.max(now_secs);
                Some(task.clone())
            }
            PoolEvent::SessionEnded {
                session_id,
                exit_code,
                ..
            } => {
                let task = self
                    .tasks
                    .values_mut()
                    .find(|t| t.session_id.as_ref() == Some(session_id))?;
                task.state = if *exit_code == 0 {
                    TaskState::Exited
                } else {
                    TaskState::Failed
                };
                task.attention = None;
                task.headline = format!("Exited with status {exit_code}");
                task.updated_at_secs = now_secs;
                Some(task.clone())
            }
            _ => None,
        }
    }

    fn enforce_retention_cap(&mut self) {
        while self.tasks.len() > MAX_RETAINED_TASKS {
            // Prefer evicting oldest terminal (Exited/Failed) tasks before active ones.
            let victim = self
                .tasks
                .values()
                .min_by_key(|t| {
                    let is_active = !matches!(t.state, TaskState::Exited | TaskState::Failed);
                    (
                        is_active,
                        t.updated_at_secs,
                        t.created_at_secs,
                        t.id.clone(),
                    )
                })
                .map(|t| t.id.clone());
            match victim {
                Some(id) => {
                    self.tasks.remove(&id);
                }
                None => break,
            }
        }
    }
}

/// Atomically writes `tasks` as pretty JSON to `path` via temp-file + rename.
pub fn save_tasks_atomic(path: &Path, tasks: &[TaskRecord]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let payload = serde_json::to_vec_pretty(tasks)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;

    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("tasks.json");
    let seq = TASK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> io::Result<()> {
        #[cfg(unix)]
        let mut file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)?
        };
        #[cfg(not(unix))]
        let mut file = std::fs::File::create(&tmp_path)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
        }

        file.write_all(&payload)?;
        file.sync_all()?;
        Ok(())
    })();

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

/// The pid to watch for a registering wrapper: its own, when it says it runs on this
/// daemon's installation. A pid from another machine, or from a wrapper that does not say
/// where it runs, names nothing here and is not kept.
fn watched_pid(
    pid: u32,
    wrapper_host: Option<&HostId>,
    daemon_host: Option<&HostId>,
) -> Option<u32> {
    match (wrapper_host, daemon_host) {
        (Some(wrapper), Some(daemon)) if wrapper == daemon && pid != 0 => Some(pid),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vapor_proto::{
        AccountId, AttentionKind, HandoffReceipt, ProviderKind, SessionId, SwapEpoch, TaskAttention,
    };

    fn sample_task(id: &str, updated_at: u64, state: TaskState) -> TaskRecord {
        TaskRecord {
            id: id.to_string(),
            prompt: "fix lint".to_string(),
            title: "fix-lint".to_string(),
            provider: ProviderKind::Claude,
            cwd: "/tmp/vapor".to_string(),
            project: "vapor".to_string(),
            rex_session: "vapor".to_string(),
            rex_window: Some("ci".to_string()),
            rex_block: Some("blk-1".to_string()),
            account_id: None,
            session_id: None,
            pid: None,
            state,
            headline: "Launching".to_string(),
            created_at_secs: updated_at,
            updated_at_secs: updated_at,
            host_id: None,
            tier: None,
            model: None,
            attention: None,
            origin: TaskOrigin::Dispatch,
            title_pinned: false,
        }
    }

    #[test]
    fn lifecycle_transitions_from_attach_and_pool_events() {
        let mut store = TaskStore::new();
        store.upsert(sample_task("task-1", 100, TaskState::Launching));

        let attached = store
            .attach(
                "task-1",
                &AttachTaskRequest {
                    pid: 1234,
                    host_id: Some(this_host()),
                    session_id: SessionId("sess-1".into()),
                    account_id: AccountId("claude:a".into()),
                    rex_block: Some("blk-9".into()),
                },
                Some(&this_host()),
                Some(ModelTier::Frontier),
                105,
            )
            .expect("attached");
        assert_eq!(attached.tier, Some(ModelTier::Frontier));
        assert_eq!(attached.state, TaskState::Working);
        assert_eq!(attached.pid, Some(1234));
        assert_eq!(attached.rex_block.as_deref(), Some("blk-9"));

        let limited = store
            .apply_pool_event(
                &PoolEvent::LimitHit {
                    session_id: SessionId("sess-1".into()),
                    account_id: AccountId("claude:a".into()),
                    provider: ProviderKind::Claude,
                    reason: "5h limit".into(),
                },
                110,
            )
            .expect("limit hit");
        assert_eq!(
            limited.state,
            TaskState::Working,
            "a limit starts an automatic switch; it is not a request for the person"
        );
        assert!(limited.headline.contains("5h limit"));
        assert_eq!(limited.attention, None);

        let swapped = store
            .apply_pool_event(
                &PoolEvent::HandoffCommitted(HandoffReceipt {
                    session_id: SessionId("sess-1".into()),
                    swap_epoch: SwapEpoch(1),
                    from_account: AccountId("claude:a".into()),
                    to_account: AccountId("codex:b".into()),
                    to_provider: ProviderKind::Codex,
                    committed_at_secs: 115,
                }),
                115,
            )
            .expect("handoff");
        assert_eq!(swapped.state, TaskState::Working);
        assert_eq!(swapped.provider, ProviderKind::Codex);
        assert_eq!(swapped.account_id, Some(AccountId("codex:b".into())));

        let ended = store
            .apply_pool_event(
                &PoolEvent::SessionEnded {
                    session_id: SessionId("sess-1".into()),
                    account_id: AccountId("codex:b".into()),
                    provider: ProviderKind::Codex,
                    cwd: "/tmp/vapor".into(),
                    exit_code: 0,
                    transcript_path: None,
                    duration_secs: 20,
                },
                125,
            )
            .expect("ended");
        assert_eq!(ended.state, TaskState::Exited);
    }

    #[test]
    fn a_dispatched_task_keeps_its_story_when_its_wrapper_registers_again_after_a_switch() {
        let mut store = attached_store();
        store
            .apply_pool_event(
                &PoolEvent::HandoffCommitted(HandoffReceipt {
                    session_id: SessionId("sess-1".into()),
                    swap_epoch: SwapEpoch(1),
                    from_account: AccountId("claude:a".into()),
                    to_account: AccountId("claude:b".into()),
                    to_provider: ProviderKind::Claude,
                    committed_at_secs: 110,
                }),
                110,
            )
            .expect("switched");
        assert_eq!(store.get("task-1").unwrap().pid, None);

        let again = store
            .attach(
                "task-1",
                &AttachTaskRequest {
                    pid: 1234,
                    host_id: Some(this_host()),
                    session_id: SessionId("sess-1".into()),
                    account_id: AccountId("claude:b".into()),
                    rex_block: None,
                },
                Some(&this_host()),
                None,
                111,
            )
            .expect("attached again");
        assert_eq!(again.pid, Some(1234));
        assert_eq!(again.account_id, Some(AccountId("claude:b".into())));
        assert_eq!(again.headline, "Continued on claude:b");
    }

    fn this_host() -> HostId {
        HostId("this-installation".into())
    }

    #[test]
    fn a_process_is_watched_only_on_the_daemons_own_installation() {
        let here = this_host();
        let elsewhere = HostId("another-machine".into());
        assert_eq!(watched_pid(77, Some(&here), Some(&here)), Some(77));
        // Another machine's pid names nothing here, or names somebody else's process.
        assert_eq!(watched_pid(77, Some(&elsewhere), Some(&here)), None);
        // A wrapper that does not say where it runs cannot be vouched for.
        assert_eq!(watched_pid(77, None, Some(&here)), None);
        assert_eq!(watched_pid(77, Some(&here), None), None);
        assert_eq!(watched_pid(0, Some(&here), Some(&here)), None);

        let mut store = TaskStore::new();
        let mut request = adopt_request("sess-far", "claude:a");
        request.host_id = Some(elsewhere);
        let task = store.adopt(&request, Some(here), None, 100);
        assert_eq!(task.pid, None);
    }

    fn adopt_request(session: &str, account: &str) -> AdoptSessionRequest {
        AdoptSessionRequest {
            pid: 4321,
            host_id: Some(this_host()),
            session_id: SessionId(session.into()),
            account_id: AccountId(account.into()),
            provider: ProviderKind::Claude,
            cwd: "/work/acme-api/".into(),
            rex_session: Some("  ".into()),
            rex_block: Some("blk-7".into()),
        }
    }

    #[test]
    fn adopting_a_terminal_session_creates_one_task_and_tracks_needs_you() {
        let mut store = TaskStore::new();
        let task = store.adopt(
            &adopt_request("sess-1", "claude:a"),
            Some(this_host()),
            None,
            100,
        );
        assert_eq!(task.id, "session-sess-1");
        assert_eq!(task.title, "acme-api");
        assert_eq!(task.project, "acme-api");
        assert_eq!(task.rex_session, "", "blank Rex ids are dropped");
        assert_eq!(task.rex_block.as_deref(), Some("blk-7"));
        assert_eq!(task.origin, TaskOrigin::Terminal);
        assert_eq!(task.state, TaskState::Working);

        // An account switch: the daemon hears of the handoff, which forgets the process,
        // and then the wrapper registers the same session again. Still one task, on the
        // new account, with a process the liveness sweep can check.
        let switched = store
            .apply_pool_event(
                &PoolEvent::HandoffCommitted(HandoffReceipt {
                    session_id: SessionId("sess-1".into()),
                    swap_epoch: SwapEpoch(1),
                    from_account: AccountId("claude:a".into()),
                    to_account: AccountId("claude:b".into()),
                    to_provider: ProviderKind::Claude,
                    committed_at_secs: 108,
                }),
                108,
            )
            .expect("switched");
        assert_eq!(
            switched.pid, None,
            "a wrapper from before 0.4 registered its client's pid, which the switch replaced"
        );
        let again = store.adopt(
            &adopt_request("sess-1", "claude:b"),
            Some(this_host()),
            Some(ModelTier::Frontier),
            110,
        );
        assert_eq!(again.id, task.id);
        assert_eq!(again.account_id, Some(AccountId("claude:b".into())));
        assert_eq!(again.pid, Some(4321));
        assert_eq!(again.headline, "Continued on claude:b");
        assert_eq!(store.list().len(), 1);

        let asked = store
            .apply_pool_event(
                &status(
                    SessionActivity::NeedsYou,
                    Some((AttentionKind::Permission, "trust this folder")),
                    None,
                ),
                120,
            )
            .expect("needs you");
        assert_eq!(asked.state, TaskState::Waiting);
        assert_eq!(asked.origin, TaskOrigin::Terminal);
    }

    #[test]
    fn a_lost_session_forgets_terminal_tasks_and_fails_dispatched_ones() {
        let mut store = TaskStore::new();
        store.adopt(
            &adopt_request("sess-1", "claude:a"),
            Some(this_host()),
            None,
            100,
        );
        let lost = store
            .session_lost(&SessionId("sess-1".into()), 200)
            .expect("lost");
        assert_eq!(lost.origin, TaskOrigin::Terminal);
        assert!(
            store.list().is_empty(),
            "terminal sessions leave no history"
        );
        assert!(
            store
                .session_lost(&SessionId("sess-1".into()), 201)
                .is_none()
        );

        let mut store = attached_store();
        let lost = store
            .session_lost(&SessionId("sess-1".into()), 200)
            .expect("lost");
        assert_eq!(lost.state, TaskState::Failed);
        assert_eq!(lost.headline, "Session ended unexpectedly");
        assert_eq!(store.get("task-1").unwrap().state, TaskState::Failed);
        assert!(
            store
                .session_lost(&SessionId("sess-1".into()), 201)
                .is_none(),
            "a finished task is not reported lost twice"
        );
    }

    fn attached_store() -> TaskStore {
        let mut store = TaskStore::new();
        store.upsert(sample_task("task-1", 100, TaskState::Launching));
        store
            .attach(
                "task-1",
                &AttachTaskRequest {
                    pid: 1234,
                    host_id: Some(this_host()),
                    session_id: SessionId("sess-1".into()),
                    account_id: AccountId("claude:a".into()),
                    rex_block: None,
                },
                Some(&this_host()),
                None,
                105,
            )
            .expect("attached");
        store
    }

    fn status(
        activity: SessionActivity,
        attention: Option<(AttentionKind, &str)>,
        detail: Option<&str>,
    ) -> PoolEvent {
        PoolEvent::SessionStatus {
            session_id: SessionId("sess-1".into()),
            activity,
            attention: attention.map(|(kind, message)| TaskAttention {
                kind,
                message: message.to_string(),
                since_secs: 200,
            }),
            detail: detail.map(str::to_string),
        }
    }

    #[test]
    fn session_status_sets_and_clears_needs_you() {
        let mut store = attached_store();

        let asked = store
            .apply_pool_event(
                &status(
                    SessionActivity::NeedsYou,
                    Some((AttentionKind::Permission, "Allow Bash: cargo test")),
                    None,
                ),
                200,
            )
            .expect("needs you");
        assert_eq!(asked.state, TaskState::Waiting);
        assert_eq!(
            asked.attention.as_ref().map(|a| a.kind),
            Some(AttentionKind::Permission)
        );
        assert_eq!(asked.headline, "Allow Bash: cargo test");

        // The same report again changes nothing, so no duplicate update is broadcast.
        assert!(
            store
                .apply_pool_event(
                    &status(
                        SessionActivity::NeedsYou,
                        Some((AttentionKind::Permission, "Allow Bash: cargo test")),
                        None,
                    ),
                    201,
                )
                .is_none()
        );

        let working = store
            .apply_pool_event(&status(SessionActivity::Working, None, None), 210)
            .expect("working");
        assert_eq!(working.state, TaskState::Working);
        assert_eq!(working.attention, None, "answering clears needs you");

        let idle = store
            .apply_pool_event(&status(SessionActivity::Idle, None, None), 220)
            .expect("idle");
        assert_eq!(idle.state, TaskState::Idle);
        assert_eq!(idle.headline, "Ready");
        assert_eq!(idle.attention, None);

        // "Needs you" with no reason never raises the badge.
        let mut store = attached_store();
        let vague = store
            .apply_pool_event(&status(SessionActivity::NeedsYou, None, None), 230)
            .expect("idle");
        assert_eq!(vague.state, TaskState::Idle);
        assert_eq!(vague.attention, None);
    }

    #[test]
    fn session_status_never_revives_a_finished_task_and_end_clears_attention() {
        let mut store = attached_store();
        store
            .apply_pool_event(
                &status(
                    SessionActivity::NeedsYou,
                    Some((AttentionKind::Question, "Which database?")),
                    None,
                ),
                200,
            )
            .expect("needs you");
        let ended = store
            .apply_pool_event(
                &PoolEvent::SessionEnded {
                    session_id: SessionId("sess-1".into()),
                    account_id: AccountId("claude:a".into()),
                    provider: ProviderKind::Claude,
                    cwd: "/tmp/vapor".into(),
                    exit_code: 0,
                    transcript_path: None,
                    duration_secs: 20,
                },
                240,
            )
            .expect("ended");
        assert_eq!(ended.state, TaskState::Exited);
        assert_eq!(ended.attention, None);

        assert!(
            store
                .apply_pool_event(&status(SessionActivity::Working, None, None), 250)
                .is_none(),
            "a late status report must not revive a finished task"
        );
        assert_eq!(store.get("task-1").unwrap().state, TaskState::Exited);
    }

    #[test]
    fn enforces_max_100_tasks_evicting_oldest_completed_first() {
        let mut store = TaskStore::new();
        for i in 0..105u64 {
            let state = if i < 10 {
                TaskState::Exited
            } else {
                TaskState::Working
            };
            store.upsert(sample_task(&format!("task-{i:03}"), 1000 + i, state));
        }
        assert_eq!(store.list().len(), MAX_RETAINED_TASKS);
        assert!(store.get("task-000").is_none());
        assert!(store.get("task-004").is_none());
        assert!(store.get("task-005").is_some());
        assert!(store.get("task-104").is_some());
    }

    #[cfg(unix)]
    #[test]
    fn save_tasks_atomic_sets_0600_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("vapor-tasks-mode-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("tasks.json");
        save_tasks_atomic(&path, &[sample_task("task-1", 100, TaskState::Launching)])
            .expect("save_tasks_atomic");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "tasks.json should be mode 0600");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
