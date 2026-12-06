//! Unified `~/.local/share/vapor/vapor.db` WAL SQLite store for Vapor:
//! - Unlimited `core_tasks` + seamless `~/.config/vapor/tasks.json` migration,
//! - Trigger-deduplicated `_vapor_outbox`, `HlcClock`, `scrub_secrets`, field-level HLC LWW + `max(fence)`,
//! - Stepped `20ms` watermark garbage collection,
//! - Content-addressed `_vapor_blobs`,
//! - Local `_vapor_vec_index` + `FTS5` Two-Pass Hybrid Search (`256-bit` Hamming -> `256d int8` + BM25 RRF),
//! - First-party `@vapor/forum` (`plugin_forum__*`) engine & `prime(project, max_tokens)`,
//! - `_vapor_plugins` registry with Ed25519 verification & permission-diff gating.

pub mod facets;
mod forum_merge;
pub mod hlc;
mod offers;
mod registry_store;
pub mod replication;
pub use offers::{MAX_PACKAGE_BYTES, SignedPackage, SignedPluginOffer, verify_package_publisher};
pub use plugins::{FIRST_PARTY_PUBLISHER, RegistryPreview};
pub mod plugins;
pub mod scrub;
pub mod sqlite_ffi;
pub mod sync_blobs;
pub mod vectors;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use vapor_proto::{
    ForumDecision, ForumDecisionStatus, ForumPost, ForumPrimeContext, ForumQuestion,
    ForumQuestionAudience, ForumSnapshot, ForumTask, ForumThread, HlcStamp, HybridSearchHit,
    PluginPermissions, SyncChange, SyncOp, TaskRecord,
};

mod history;
pub use history::{HistoryCursor, HistoryPage};

pub use hlc::{HlcClock, normalize_device_hex16};
pub use plugins::{
    PermissionDiff, RegisteredPluginRecord, diff_plugin_permissions, generate_ed25519_keypair,
    hex_decode, hex_encode, personal_lens_parent, publisher_from_key, sign_plugin_bundle,
    verify_plugin_bundle_ed25519,
};
pub use scrub::{scrub_secrets, scrub_text_secrets};
use sqlite_ffi::{SqlVal, SqliteConn};
pub use vectors::{
    IndexedDoc, KEPT_DECISION_BOOST, RRF_K, cosine_similarity_int8, embed_text_256d,
    fuse_two_pass_and_fts, hamming_distance_256,
};

/// Default database path relative to `$HOME`: `~/.local/share/vapor/vapor.db`.
#[must_use]
pub fn default_vapor_db_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join(".local")
        .join("share")
        .join("vapor")
        .join("vapor.db")
}

/// Content-addressed binary blob loaded from `_vapor_blobs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredBlob {
    pub sha256: String,
    pub bytes: usize,
    pub mime: String,
    pub data: Vec<u8>,
    pub ref_count: i64,
    pub created_at_secs: u64,
}

/// Summary of applying remote D1 `SyncChange` records.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ApplySyncReport {
    pub applied_rows: usize,
    pub skipped_stale_fields: usize,
    pub head_watermark_seq: i64,
}

/// Summary of a stepped `20ms` watermark garbage-collection pass.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GcStepReport {
    pub pruned_outbox: usize,
    pub pruned_tombstones: usize,
    pub pruned_blobs: usize,
    pub completed: bool,
}

/// Claim outcome returned by `forum_claim_task`, including any advisory path overlap notices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForumClaimOutcome {
    pub task: ForumTask,
    pub overlapping_tasks: Vec<String>,
}

struct StoreInner {
    conn: SqliteConn,
    clock: HlcClock,
    fts5_enabled: bool,
}

fn reserve_stamp(conn: &SqliteConn, device: &str, floor: u64) -> Result<HlcStamp, String> {
    // SQLite arbitrates between simultaneous writers and survives process restarts and wall-clock rollback.
    let rows = conn.query(
        "INSERT INTO _vapor_meta(key,value) VALUES('clock',?1)
        ON CONFLICT(key) DO UPDATE SET value=MAX(CAST(_vapor_meta.value AS INTEGER)+1,?1)
        RETURNING CAST(value AS INTEGER)",
        &[SqlVal::from(floor)],
    )?;
    let packed = rows.first().ok_or("clock allocation failed")?.get_u64(0);
    if packed >= 100_000_000_000_000_000 {
        return Err("HLC overflow".into());
    }
    Ok(HlcStamp::format(
        packed / 10_000,
        (packed % 10_000) as u16,
        device,
    ))
}
impl StoreInner {
    fn stamp(&self, ms: u64) -> Result<HlcStamp, String> {
        reserve_stamp(
            &self.conn,
            self.clock.device_hex16(),
            ms.min(9_999_999_999_999) * 10_000,
        )
    }
}

/// Roll back a multi-table Forum mutation if any projection, index or outbox write fails.
struct ForumMutation<'a> {
    inner: &'a mut StoreInner,
    committed: bool,
}

impl Drop for ForumMutation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.inner.conn.exec_batch("ROLLBACK");
        }
    }
}

fn forum_mutation<T>(
    inner: &mut StoreInner,
    write: impl FnOnce(&mut StoreInner) -> Result<T, String>,
) -> Result<T, String> {
    inner.conn.exec_batch("BEGIN IMMEDIATE")?;
    let mut transaction = ForumMutation {
        inner,
        committed: false,
    };
    let result = write(transaction.inner)?;
    transaction.inner.conn.exec_batch("COMMIT")?;
    transaction.committed = true;
    Ok(result)
}

/// Thread-safe handle to `~/.local/share/vapor/vapor.db` (or an `:memory:` instance).
#[derive(Clone)]
pub struct VaporStore {
    inner: Arc<Mutex<StoreInner>>,
}

impl std::fmt::Debug for VaporStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaporStore").finish_non_exhaustive()
    }
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS _vapor_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS _vapor_sync_suppress (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    suppress INTEGER NOT NULL DEFAULT 0
);
INSERT OR IGNORE INTO _vapor_sync_suppress (id, suppress) VALUES (1, 0);

-- Last server state for extensions absent on this client, plus durable delete clocks.
CREATE TABLE IF NOT EXISTS _vapor_sync_envelopes (
    namespace TEXT NOT NULL,
    table_name TEXT NOT NULL,
    pk TEXT NOT NULL,
    server_seq INTEGER NOT NULL,
    hlc TEXT NOT NULL,
    fence INTEGER NOT NULL,
    op TEXT NOT NULL,
    col_hlcs TEXT NOT NULL,
    envelope_json TEXT NOT NULL,
    PRIMARY KEY(namespace,table_name,pk)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS _vapor_outbox (
    local_seq INTEGER PRIMARY KEY AUTOINCREMENT,
    namespace TEXT NOT NULL,
    table_name TEXT NOT NULL,
    pk TEXT NOT NULL,
    op TEXT NOT NULL,
    hlc TEXT NOT NULL,
    fence INTEGER NOT NULL DEFAULT 0,
    changed_cols_json TEXT NOT NULL DEFAULT '[]',
    envelope_json TEXT NOT NULL DEFAULT '{}',
    UNIQUE(namespace, table_name, pk)
);

CREATE TABLE IF NOT EXISTS _vapor_sync_deferred (
    local_seq INTEGER PRIMARY KEY REFERENCES _vapor_outbox(local_seq) ON DELETE CASCADE,
    reason TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS trg_sync_clear_deferred AFTER DELETE ON _vapor_outbox
BEGIN
    DELETE FROM _vapor_sync_deferred WHERE local_seq=OLD.local_seq;
END;

CREATE INDEX IF NOT EXISTS idx_legacy_record_facets_seq ON _vapor_sync_envelopes(server_seq)
WHERE namespace='core' AND table_name='core_record_facets';

CREATE TABLE IF NOT EXISTS core_record_facets (
    kind TEXT NOT NULL, entity_id TEXT NOT NULL, namespace TEXT NOT NULL,
    value_json TEXT, hlc TEXT NOT NULL,
    PRIMARY KEY(kind,entity_id,namespace)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS core_tasks (
    id TEXT PRIMARY KEY,
    record_json TEXT NOT NULL,
    facets_json TEXT NOT NULL DEFAULT '{}',
    field_hlcs_json TEXT NOT NULL DEFAULT '{}',
    hlc TEXT NOT NULL,
    fence INTEGER NOT NULL DEFAULT 0,
    changed_cols_json TEXT NOT NULL DEFAULT '[]',
    envelope_json TEXT NOT NULL DEFAULT '{}',
    updated_at_secs INTEGER NOT NULL,
    deleted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_core_tasks_updated ON core_tasks(deleted, updated_at_secs DESC);
-- A legacy row without host_id belongs only to the daemon that originally wrote its id.
-- The id field clock is immutable across remote merges and newer edits to the row.
CREATE VIEW IF NOT EXISTS task_history_origins AS
SELECT rowid AS task_rowid,id,updated_at_secs,
       coalesce('h:' || json_extract(record_json,'$.host_id'),
                'd:' || substr(json_extract(field_hlcs_json,'$.id'),-16)) AS origin
FROM core_tasks WHERE deleted=0;
CREATE INDEX IF NOT EXISTS idx_core_tasks_history_origin ON core_tasks(
    coalesce('h:' || json_extract(record_json,'$.host_id'),
             'd:' || substr(json_extract(field_hlcs_json,'$.id'),-16)),
    updated_at_secs DESC,id DESC
) WHERE deleted=0;

-- Trigger-deduplicated outbox on core_tasks: 50 rapid local updates to one task collapse into 1 outbox row!
CREATE TRIGGER IF NOT EXISTS trg_core_tasks_outbox_ins
AFTER INSERT ON core_tasks
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'core' AND table_name = 'core_tasks' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES (
        'core',
        'core_tasks',
        NEW.id,
        CASE WHEN NEW.deleted = 1 THEN 'delete' ELSE 'upsert' END,
        NEW.hlc,
        NEW.fence,
        NEW.changed_cols_json,
        NEW.envelope_json
    );
END;

CREATE TRIGGER IF NOT EXISTS trg_core_tasks_outbox_upd
AFTER UPDATE ON core_tasks
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'core' AND table_name = 'core_tasks' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES (
        'core',
        'core_tasks',
        NEW.id,
        CASE WHEN NEW.deleted = 1 THEN 'delete' ELSE 'upsert' END,
        NEW.hlc,
        NEW.fence,
        NEW.changed_cols_json,
        NEW.envelope_json
    );
END;

CREATE TABLE IF NOT EXISTS _vapor_blobs (
    sha256 TEXT PRIMARY KEY,
    bytes INTEGER NOT NULL,
    mime TEXT NOT NULL,
    data BLOB NOT NULL,
    ref_count INTEGER NOT NULL DEFAULT 1,
    created_at_secs INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS _vapor_vec_index (
    content_sha256 TEXT PRIMARY KEY,
    doc_id TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    project TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    is_kept_decision INTEGER NOT NULL DEFAULT 0,
    model_id TEXT NOT NULL,
    vec_int8 BLOB NOT NULL,
    vec_bits BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_vec_project ON _vapor_vec_index(project);
CREATE INDEX IF NOT EXISTS idx_vec_provider ON _vapor_vec_index(model_id, project, doc_id);

CREATE TABLE IF NOT EXISTS _vapor_staged_packages (
    id TEXT NOT NULL, sha256 TEXT NOT NULL, publisher TEXT NOT NULL, bundle BLOB NOT NULL,
    PRIMARY KEY(id,sha256)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS _vapor_plugin_offers (
    id TEXT PRIMARY KEY, hlc TEXT NOT NULL, publisher TEXT NOT NULL, sha256 TEXT NOT NULL,
    signature TEXT NOT NULL, bundle BLOB
);
CREATE TABLE IF NOT EXISTS _vapor_plugins (
    plugin_id TEXT PRIMARY KEY,
    version TEXT NOT NULL,
    signer_pubkey_hex TEXT NOT NULL,
    signature_hex TEXT NOT NULL,
    permissions_json TEXT NOT NULL,
    approved_permissions_json TEXT NOT NULL,
    source_ts TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    installed_at_secs INTEGER NOT NULL
);

-- First-party @vapor/forum schema (<= 3 secondary indexes per synced table)
CREATE TABLE IF NOT EXISTS plugin_forum__threads (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    created_by TEXT NOT NULL,
    hlc TEXT NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '{}',
    created_at_secs INTEGER NOT NULL,
    updated_at_secs INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_forum_threads_project ON plugin_forum__threads(project, updated_at_secs DESC);

CREATE TRIGGER IF NOT EXISTS trg_forum_threads_outbox_ins
AFTER INSERT ON plugin_forum__threads
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'threads' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'threads', NEW.id, 'upsert', NEW.hlc, 0, '["project","title","status","created_by","updated_at_secs"]', NEW.envelope_json);
END;

CREATE TRIGGER IF NOT EXISTS trg_forum_threads_outbox_upd
AFTER UPDATE ON plugin_forum__threads
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'threads' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'threads', NEW.id, 'upsert', NEW.hlc, 0, '["project","title","status","created_by","updated_at_secs"]', NEW.envelope_json);
END;

CREATE TABLE IF NOT EXISTS plugin_forum__posts (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL,
    project TEXT NOT NULL,
    author TEXT NOT NULL,
    body TEXT NOT NULL,
    hlc TEXT NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '{}',
    created_at_secs INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_forum_posts_thread ON plugin_forum__posts(thread_id, created_at_secs ASC);
CREATE INDEX IF NOT EXISTS idx_forum_posts_project ON plugin_forum__posts(project, created_at_secs DESC);

CREATE TRIGGER IF NOT EXISTS trg_forum_posts_outbox_ins
AFTER INSERT ON plugin_forum__posts
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'posts' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'posts', NEW.id, 'upsert', NEW.hlc, 0, '["thread_id","project","author","body","created_at_secs"]', NEW.envelope_json);
END;

CREATE TABLE IF NOT EXISTS plugin_forum__tasks (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    title TEXT NOT NULL,
    status TEXT NOT NULL,
    assignee TEXT,
    fence INTEGER NOT NULL DEFAULT 0,
    advisory_paths_json TEXT NOT NULL DEFAULT '[]',
    hlc TEXT NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '{}',
    updated_at_secs INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_forum_tasks_project ON plugin_forum__tasks(project, updated_at_secs DESC);

CREATE TRIGGER IF NOT EXISTS trg_forum_tasks_outbox_ins
AFTER INSERT ON plugin_forum__tasks
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'tasks' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'tasks', NEW.id, 'upsert', NEW.hlc, NEW.fence, '["project","title","status","assignee","advisory_paths","depends_on"]', NEW.envelope_json);
END;

CREATE TRIGGER IF NOT EXISTS trg_forum_tasks_outbox_upd
AFTER UPDATE ON plugin_forum__tasks
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'tasks' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'tasks', NEW.id, 'upsert', NEW.hlc, NEW.fence, '["project","title","status","assignee","advisory_paths","depends_on"]', NEW.envelope_json);
END;

CREATE TABLE IF NOT EXISTS plugin_forum__task_deps (
    task_id TEXT NOT NULL,
    depends_on_id TEXT NOT NULL,
    hlc TEXT NOT NULL,
    PRIMARY KEY (task_id, depends_on_id)
);

CREATE TABLE IF NOT EXISTS plugin_forum__questions (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    audience TEXT NOT NULL,
    author TEXT NOT NULL,
    question TEXT NOT NULL,
    answer TEXT,
    answered_by TEXT,
    promoted_decision_id TEXT,
    hlc TEXT NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '{}',
    created_at_secs INTEGER NOT NULL,
    updated_at_secs INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_forum_questions_project ON plugin_forum__questions(project, audience, updated_at_secs DESC);

CREATE TRIGGER IF NOT EXISTS trg_forum_questions_outbox_ins
AFTER INSERT ON plugin_forum__questions
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'questions' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'questions', NEW.id, 'upsert', NEW.hlc, 0, '["project","audience","author","question","answer","answered_by","promoted_decision_id"]', NEW.envelope_json);
END;

CREATE TRIGGER IF NOT EXISTS trg_forum_questions_outbox_upd
AFTER UPDATE ON plugin_forum__questions
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'questions' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'questions', NEW.id, 'upsert', NEW.hlc, 0, '["project","audience","author","question","answer","answered_by","promoted_decision_id"]', NEW.envelope_json);
END;

CREATE TABLE IF NOT EXISTS plugin_forum__decisions (
    id TEXT PRIMARY KEY,
    project TEXT NOT NULL,
    title TEXT NOT NULL,
    summary TEXT NOT NULL,
    status TEXT NOT NULL,
    author TEXT NOT NULL,
    hlc TEXT NOT NULL,
    envelope_json TEXT NOT NULL DEFAULT '{}',
    created_at_secs INTEGER NOT NULL,
    updated_at_secs INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_forum_decisions_project ON plugin_forum__decisions(project, status, updated_at_secs DESC);

CREATE TRIGGER IF NOT EXISTS trg_forum_decisions_outbox_ins
AFTER INSERT ON plugin_forum__decisions
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'decisions' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'decisions', NEW.id, 'upsert', NEW.hlc, 0, '["project","title","summary","status","author"]', NEW.envelope_json);
END;

CREATE TRIGGER IF NOT EXISTS trg_forum_decisions_outbox_upd
AFTER UPDATE ON plugin_forum__decisions
WHEN (SELECT suppress FROM _vapor_sync_suppress WHERE id = 1) = 0
BEGIN
    DELETE FROM _vapor_outbox WHERE namespace = 'plugin:forum' AND table_name = 'decisions' AND pk = NEW.id;
    INSERT INTO _vapor_outbox (namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json)
    VALUES ('plugin:forum', 'decisions', NEW.id, 'upsert', NEW.hlc, 0, '["project","title","summary","status","author"]', NEW.envelope_json);
END;
"#;

const FTS5_SQL: &str = r#"
CREATE VIRTUAL TABLE IF NOT EXISTS _vapor_search_fts USING fts5(
    doc_id UNINDEXED,
    kind UNINDEXED,
    project,
    title,
    body
);
"#;

fn now_ms_system() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl VaporStore {
    /// Opens an in-memory WAL-compatible SQLite store (`:memory:`).
    pub fn open_in_memory(device_id: &str) -> Result<Self, String> {
        let conn = SqliteConn::open_in_memory()?;
        Self::from_conn(conn, device_id)
    }

    /// Opens `~/.local/share/vapor/vapor.db` (or a custom path) and runs schema + FTS5 migrations.
    pub fn open(path: &Path, device_id: &str) -> Result<Self, String> {
        let conn = SqliteConn::open_file(path)?;
        Self::from_conn(conn, device_id)
    }

    /// Opens `<home>/.local/share/vapor/vapor.db` and seamlessly imports legacy
    /// `<home>/.config/vapor/tasks.json` on first open if present.
    pub fn open_for_home(home_dir: &Path, device_id: &str) -> Result<Self, String> {
        let db_path = default_vapor_db_path(home_dir);
        let store = Self::open(&db_path, device_id)?;
        let legacy_tasks = home_dir.join(".config").join("vapor").join("tasks.json");
        let _ = store.import_legacy_tasks_json_once(&legacy_tasks)?;
        Ok(store)
    }

    fn from_conn(conn: SqliteConn, device_id: &str) -> Result<Self, String> {
        conn.exec_batch(SCHEMA_SQL)?;
        conn.exec_batch(include_str!("forum_clocks.sql"))?;
        facets::restore_older_client_records(&conn)?;
        let fts5_enabled = conn.exec_batch(FTS5_SQL).is_ok();
        Ok(Self {
            inner: Arc::new(Mutex::new(StoreInner {
                conn,
                clock: HlcClock::new(device_id),
                fts5_enabled,
            })),
        })
    }

    /// Returns the normalized 16-hex device ID used by this store's [`HlcClock`].
    pub fn device_id(&self) -> String {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clock
            .device_hex16()
            .to_string()
    }

    /// Generates a new monotonic [`HlcStamp`] at `now_ms`.
    pub fn next_hlc(&self, now_ms: u64) -> Result<HlcStamp, String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stamp(now_ms)
    }

    /// Imports legacy `tasks.json` once (idempotent via `_vapor_meta['legacy_tasks_imported']`).
    /// Preserves every task without any 100-task eviction cap.
    pub fn import_legacy_tasks_json_once(&self, tasks_json_path: &Path) -> Result<usize, String> {
        let raw = match std::fs::read(tasks_json_path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.to_string()),
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let StoreInner {
            conn,
            clock,
            fts5_enabled,
        } = &mut *guard;
        conn.with_tx(|conn| {
            if !conn
                .query(
                    "SELECT 1 FROM _vapor_meta WHERE key = 'legacy_tasks_imported'",
                    &[],
                )?
                .is_empty()
            {
                return Ok(0);
            }
            let records: Vec<TaskRecord> = if raw.trim_ascii().is_empty() {
                Vec::new()
            } else {
                serde_json::from_slice(&raw)
                    .map_err(|e| format!("invalid legacy tasks.json: {e}"))?
            };
            let mut count = 0;
            let now = now_ms_system();
            for record in records {
                // Preserve pre-existing rows, including tombstones from a more recent device.
                if conn
                    .query(
                        "SELECT 1 FROM core_tasks WHERE id=?1",
                        &[SqlVal::from(record.id.as_str())],
                    )?
                    .is_empty()
                {
                    write_task(
                        conn,
                        *fts5_enabled,
                        reserve_stamp(
                            conn,
                            clock.device_hex16(),
                            now.min(9_999_999_999_999) * 10_000,
                        )?,
                        &record,
                        0,
                    )?;
                    count += 1;
                }
            }
            conn.execute(
                "INSERT INTO _vapor_meta (key,value) VALUES ('legacy_tasks_imported','1')",
                &[],
            )?;
            Ok(count)
        })
    }

    // -------------------------------------------------------------------------
    // Core Tasks (Unlimited Retention + Facets + Trigger-Deduplicated Outbox)
    // -------------------------------------------------------------------------

    /// Inserts or updates a [`TaskRecord`] in `core_tasks` (retaining unlimited task history).
    pub fn upsert_task(&self, task: &TaskRecord) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        upsert_task_locked(&mut guard, task, 0, now_ms_system())
    }

    /// Inserts or updates a [`TaskRecord`] with an explicit fencing token and wall-clock `now_ms`.
    pub fn upsert_task_fenced(
        &self,
        task: &TaskRecord,
        fence: i64,
        now_ms: u64,
    ) -> Result<HlcStamp, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        upsert_task_locked(&mut guard, task, fence, now_ms)?;
        let rows = guard.conn.query(
            "SELECT hlc FROM core_tasks WHERE id = ?1",
            &[SqlVal::from(task.id.as_str())],
        )?;
        Ok(HlcStamp(
            rows.first().map(|r| r.get_string(0)).unwrap_or_default(),
        ))
    }

    /// Merges plugin-generated facets into an existing task's `facets` bag.
    pub fn merge_task_facets(
        &self,
        task_id: &str,
        facets: &BTreeMap<String, Value>,
        now_secs: u64,
    ) -> Result<Option<TaskRecord>, String> {
        if facets.is_empty() {
            return self.get_task(task_id);
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut current) = get_task_locked(&guard.conn, task_id)? else {
            return Ok(None);
        };
        for (ns, val) in facets {
            current.facets.insert(ns.clone(), val.clone());
        }
        current.updated_at_secs = current.updated_at_secs.max(now_secs);
        upsert_task_locked(&mut guard, &current, 0, now_ms_system())?;
        Ok(Some(current))
    }

    /// Looks up an active (non-deleted) [`TaskRecord`] by ID.
    pub fn get_task(&self, id: &str) -> Result<Option<TaskRecord>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        get_task_locked(&guard.conn, id)
    }

    /// Lists all non-deleted [`TaskRecord`]s ordered by `updated_at_secs DESC` (no 100-task cap!).
    pub fn list_tasks(&self) -> Result<Vec<TaskRecord>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT record_json, facets_json FROM core_tasks WHERE deleted = 0 ORDER BY updated_at_secs DESC, id ASC",
            &[],
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            if let Ok(mut rec) = serde_json::from_str::<TaskRecord>(&row.get_string(0)) {
                if let Ok(facets) =
                    serde_json::from_str::<BTreeMap<String, Value>>(&row.get_string(1))
                    && !facets.is_empty()
                {
                    rec.facets = facets;
                }
                out.push(rec);
            }
        }
        out.sort_by(|a, b| {
            b.updated_at_secs
                .cmp(&a.updated_at_secs)
                .then_with(|| b.created_at_secs.cmp(&a.created_at_secs))
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    /// Marks a task deleted (tombstoned for D1 sync and removed from `list_tasks`).
    pub fn remove_task(&self, id: &str, now_secs: u64) -> Result<bool, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        forum_mutation(&mut guard, |guard| {
            let existing = guard.conn.query(
                "SELECT deleted, fence FROM core_tasks WHERE id = ?1",
                &[SqlVal::from(id)],
            )?;
            let Some(row) = existing.first() else {
                return Ok(false);
            };
            if row.get_i64(0) == 1 {
                return Ok(false);
            }
            let fence = row.get_i64(1);
            let hlc = guard.stamp(now_ms_system())?;
            guard.conn.execute(
                "UPDATE core_tasks
             SET deleted = 1, hlc = ?2, fence = ?3, changed_cols_json = '[\"deleted\"]',
                 envelope_json = '{}', updated_at_secs = ?4
             WHERE id = ?1",
                &[
                    SqlVal::from(id),
                    SqlVal::from(hlc.as_str()),
                    SqlVal::from(fence),
                    SqlVal::from(now_secs),
                ],
            )?;
            remove_doc_index_locked(&guard.conn, guard.fts5_enabled, &format!("task:{id}"))?;
            Ok(true)
        })
    }

    // -------------------------------------------------------------------------
    // Outbox, Field-Level HLC LWW + max(fence) Sync, and Stepped 20ms GC
    // -------------------------------------------------------------------------

    /// Reads up to `limit` pending deduplicated [`SyncOp`]s from `_vapor_outbox` ordered by `local_seq ASC`.
    pub fn pending_outbox_ops(&self, limit: usize) -> Result<Vec<SyncOp>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT local_seq, namespace, table_name, pk, op, hlc, fence, changed_cols_json, envelope_json
             FROM _vapor_outbox WHERE local_seq NOT IN (SELECT local_seq FROM _vapor_sync_deferred)
             ORDER BY local_seq ASC
             LIMIT ?1",
            &[SqlVal::from(limit as i64)],
        )?;
        let mut ops = Vec::with_capacity(rows.len());
        for row in rows {
            let changed_cols: Vec<String> =
                serde_json::from_str(&row.get_string(7)).unwrap_or_default();
            let mut envelope: Value = serde_json::from_str(&row.get_string(8))
                .unwrap_or(Value::Object(Default::default()));
            scrub_secrets(&mut envelope);
            ops.push(SyncOp {
                local_seq: row.get_i64(0),
                namespace: row.get_string(1),
                table: row.get_string(2),
                pk: row.get_string(3),
                op: row.get_string(4),
                hlc: HlcStamp(row.get_string(5)),
                fence: row.get_i64(6),
                changed_cols: changed_cols
                    .into_iter()
                    .filter(|k| k != "pid")
                    .map(|k| {
                        let v = envelope.get(&k).cloned().unwrap_or(Value::Null);
                        (k, v)
                    })
                    .collect(),
                envelope,
            });
        }
        Ok(ops)
    }

    /// Preserve a mutation that exceeds the upstream wire limits. Editing the row
    /// replaces its sequence and makes it eligible to sync again.
    pub fn defer_oversize_op(&self, seq: i64) -> Result<(), String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.execute("INSERT OR IGNORE INTO _vapor_sync_deferred SELECT local_seq,'exceeds relay limit' FROM _vapor_outbox WHERE local_seq=?1",&[SqlVal::from(seq)])?;
        Ok(())
    }

    /// Cheap scheduling predicate, excluding rows held for a smaller replacement.
    pub fn has_sendable_ops(&self) -> Result<bool, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(!guard
            .conn
            .query(
                "SELECT 1 FROM _vapor_outbox q WHERE NOT EXISTS
            (SELECT 1 FROM _vapor_sync_deferred d WHERE d.local_seq=q.local_seq) LIMIT 1",
                &[],
            )?
            .is_empty())
    }

    /// Returns the total number of rows currently buffered in `_vapor_outbox`.
    pub fn outbox_len(&self) -> Result<usize, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard
            .conn
            .query("SELECT COUNT(*) FROM _vapor_outbox", &[])?;
        Ok(rows.first().map(|r| r.get_u64(0) as usize).unwrap_or(0))
    }

    /// Pins this local store to its relay origin and subscription account before sending any bytes.
    pub fn bind_sync_account(&self, origin: &str, account: &str) -> Result<(), String> {
        let key = serde_json::to_string(&(origin, account)).map_err(|e| e.to_string())?;
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.with_tx(|conn| {
            conn.execute(
                "INSERT OR IGNORE INTO _vapor_meta(key,value) VALUES('sync_account',?1)",
                &[SqlVal::from(key.as_str())],
            )?;
            if conn
                .query(
                    "SELECT value FROM _vapor_meta WHERE key='sync_account'",
                    &[],
                )?
                .first()
                .is_none_or(|r| r.get_string(0) != key)
            {
                return Err("this database belongs to a different sync account or relay".into());
            }
            Ok(())
        })
    }

    /// Returns the last pulled D1 `server_seq` watermark stored in `_vapor_meta`.
    pub fn sync_watermark_seq(&self) -> Result<i64, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT value FROM _vapor_meta WHERE key = 'sync_watermark_seq'",
            &[],
        )?;
        Ok(rows
            .first()
            .and_then(|r| r.get_string(0).parse::<i64>().ok())
            .unwrap_or(0))
    }

    /// Acknowledges pushed outbox entries up to `max_local_seq` (removing only rows that were not
    /// superseded by a newer `local_seq` mutation while the push was in flight).
    pub fn ack_pushed_ops(&self, max_local_seq: i64) -> Result<usize, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.execute(
            "DELETE FROM _vapor_outbox WHERE local_seq <= ?1 AND local_seq NOT IN (SELECT local_seq FROM _vapor_sync_deferred)",
            &[SqlVal::from(max_local_seq)],
        )
    }

    /// Applies remote D1 `SyncChange` records with field-level HLC LWW and `max(fence)` task claim
    /// resolution while suppressing local outbox re-emission.
    pub fn apply_remote_changes(
        &self,
        changes: &[SyncChange],
        now_ms: u64,
    ) -> Result<ApplySyncReport, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut report = ApplySyncReport::default();
        for ch in changes {
            let (ms, c, _) = ch.hlc.parse_parts().ok_or("invalid HLC")?;
            reserve_stamp(
                &guard.conn,
                guard.clock.device_hex16(),
                (ms * 10_000 + u64::from(c)).max(now_ms.min(9_999_999_999_999) * 10_000),
            )?;
        }

        let fts5_enabled = guard.fts5_enabled;
        guard.conn.with_tx(|conn| {
            conn.execute("UPDATE _vapor_sync_suppress SET suppress = 1 WHERE id = 1", &[])?;
            report.head_watermark_seq=conn.query("SELECT value FROM _vapor_meta WHERE key='sync_watermark_seq'",&[])?.first().and_then(|r|r.get_string(0).parse().ok()).unwrap_or(0);
            let apply_res = (|| -> Result<(), String> {
                for ch in changes {
                    if ch.server_seq<=report.head_watermark_seq {continue;}
                    report.head_watermark_seq=ch.server_seq;
                    apply_change(conn,fts5_enabled,ch,&mut report)?;
                }
                conn.execute(
                    "INSERT OR REPLACE INTO _vapor_meta (key, value) VALUES ('sync_watermark_seq', ?1)",
                    &[SqlVal::from(report.head_watermark_seq.to_string())],
                )?;
                Ok(())
            })();
            let _ = conn.execute("UPDATE _vapor_sync_suppress SET suppress = 0 WHERE id = 1", &[]);
            apply_res
        })?;

        Ok(report)
    }

    /// Stepped watermark garbage collection bounded by `budget` (default `20ms`) so SQLite write
    /// locks never stall UI frames or daemon dispatches.
    pub fn gc_step(
        &self,
        acked_local_seq: i64,
        tombstone_before_secs: u64,
        budget: Duration,
    ) -> Result<GcStepReport, String> {
        let start = Instant::now();
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut report = GcStepReport::default();

        // Batch 1: Acked outbox rows.
        loop {
            let n = guard.conn.execute(
                "DELETE FROM _vapor_outbox WHERE local_seq IN (
                    SELECT local_seq FROM _vapor_outbox WHERE local_seq <= ?1 AND local_seq NOT IN (SELECT local_seq FROM _vapor_sync_deferred) LIMIT 128
                 )",
                &[SqlVal::from(acked_local_seq)],
            )?;
            report.pruned_outbox += n;
            if n < 128 || start.elapsed() >= budget {
                break;
            }
        }

        if start.elapsed() >= budget {
            return Ok(report);
        }

        // Batch 2: Tombstoned core_tasks older than watermark.
        loop {
            let n = guard.conn.execute(
                "DELETE FROM core_tasks WHERE id IN (
                    SELECT id FROM core_tasks WHERE deleted = 1 AND updated_at_secs <= ?1
                      AND NOT EXISTS (SELECT 1 FROM _vapor_outbox q WHERE q.namespace='core' AND q.table_name='core_tasks' AND q.pk=core_tasks.id) LIMIT 128
                 )",
                &[SqlVal::from(tombstone_before_secs)],
            )?;
            report.pruned_tombstones += n;
            if n < 128 || start.elapsed() >= budget {
                break;
            }
        }

        if start.elapsed() >= budget {
            return Ok(report);
        }

        // Batch 3: Unreferenced blobs.
        let n = guard.conn.execute(
            "DELETE FROM _vapor_blobs WHERE sha256 IN (
                SELECT sha256 FROM _vapor_blobs WHERE ref_count <= 0 LIMIT 64
             )",
            &[],
        )?;
        report.pruned_blobs += n;
        report.completed = n < 64;
        Ok(report)
    }

    // -------------------------------------------------------------------------
    // Content-Addressed Blobs (_vapor_blobs)
    // -------------------------------------------------------------------------

    /// Stores a content-addressed blob (`sha256` hex key), deduplicating identical bytes.
    pub fn put_blob(&self, mime: &str, data: &[u8], now_secs: u64) -> Result<String, String> {
        let digest = Sha256::digest(data);
        let sha256 = hex_encode(&digest);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conn.execute(
            "INSERT INTO _vapor_blobs (sha256, bytes, mime, data, ref_count, created_at_secs)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)
             ON CONFLICT(sha256) DO UPDATE SET ref_count = _vapor_blobs.ref_count + 1",
            &[
                SqlVal::from(sha256.as_str()),
                SqlVal::from(data.len() as i64),
                SqlVal::from(mime),
                SqlVal::from(data.to_vec()),
                SqlVal::from(now_secs),
            ],
        )?;
        Ok(sha256)
    }

    /// Retrieves a content-addressed blob by its 64-hex `sha256` digest.
    pub fn get_blob(&self, sha256: &str) -> Result<Option<StoredBlob>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT sha256, bytes, mime, data, ref_count, created_at_secs
             FROM _vapor_blobs WHERE sha256 = ?1",
            &[SqlVal::from(sha256)],
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(StoredBlob {
            sha256: row.get_string(0),
            bytes: row.get_u64(1) as usize,
            mime: row.get_string(2),
            data: row.get_blob(3),
            ref_count: row.get_i64(4),
            created_at_secs: row.get_u64(5),
        }))
    }

    /// Decrements a blob's reference count so stepped GC can reclaim unreferenced blobs.
    pub fn release_blob(&self, sha256: &str) -> Result<bool, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let changed = guard.conn.execute(
            "UPDATE _vapor_blobs SET ref_count = MAX(0, ref_count - 1) WHERE sha256 = ?1",
            &[SqlVal::from(sha256)],
        )?;
        Ok(changed > 0)
    }

    // -------------------------------------------------------------------------
    // Local Vector Index + FTS5 Two-Pass Hybrid Search
    // -------------------------------------------------------------------------

    /// Indexes or updates a document in `_vapor_vec_index` and local `FTS5`.
    pub fn index_document(
        &self,
        doc_id: &str,
        kind: &str,
        project: &str,
        title: &str,
        body: &str,
        is_kept_decision: bool,
    ) -> Result<(), String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        index_doc_locked(
            &guard.conn,
            guard.fts5_enabled,
            doc_id,
            kind,
            project,
            title,
            body,
            is_kept_decision,
        )
    }

    /// Runs Two-Pass Hybrid Search (`256-bit` Hamming coarse -> `256d int8` cosine rescore +
    /// SQLite `FTS5` BM25 RRF + `kept` Forum decision boost).
    pub fn hybrid_search(
        &self,
        project: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<HybridSearchHit>, String> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let (q_int8, q_bits) = embed_text_256d(trimmed);
        self.search_in_vector_space(
            project,
            trimmed,
            &q_int8,
            &q_bits,
            limit,
            "vapor-hash-256d-v1",
        )
    }

    /// Store a media document in the local search index, including its actual model vector, atomically.
    /// The source pixels and audio never enter SQLite or the sync outbox.
    pub fn index_local_media(
        &self,
        id: &str,
        kind: &str,
        project: &str,
        title: &str,
        vector: &[i8; 256],
        bits: &[u8; 32],
    ) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("media:{id}");
        forum_mutation(&mut guard, |inner| {
            index_doc_locked(
                &inner.conn,
                inner.fts5_enabled,
                &id,
                kind,
                project,
                title,
                "",
                false,
            )?;
            inner.conn.execute(
                "UPDATE _vapor_vec_index SET model_id = 'embeddinggemma-2', vec_int8 = ?1, vec_bits = ?2 WHERE doc_id = ?3",
                &[SqlVal::from(vector.iter().map(|&v| v as u8).collect::<Vec<_>>()), SqlVal::from(bits.to_vec()), SqlVal::from(id.as_str())],
            )?;
            Ok(())
        })
    }

    /// Runs Two-Pass Hybrid Search using caller-supplied `256d int8` + `256-bit` query embeddings.
    pub fn hybrid_search_with_embedding(
        &self,
        project: Option<&str>,
        query: &str,
        query_int8: &[i8; 256],
        query_bits: &[u8; 32],
        limit: usize,
    ) -> Result<Vec<HybridSearchHit>, String> {
        self.search_in_vector_space(
            project,
            query,
            query_int8,
            query_bits,
            limit,
            "embeddinggemma-2",
        )
    }

    /// Returns a bounded batch for the local embedding service. Only the content hash may authorize
    /// applying the result, since the document can change while inference is in flight.
    pub fn pending_embeddings(
        &self,
        project: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String)>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT content_sha256, substr(title || char(10) || body, 1, 4096)
             FROM _vapor_vec_index WHERE model_id = 'vapor-hash-256d-v1'
             AND (?1 IS NULL OR project = ?1) ORDER BY doc_id LIMIT ?2",
            &[
                project.map(SqlVal::from).unwrap_or(SqlVal::Null),
                SqlVal::from(limit.min(32) as i64),
            ],
        )?;
        Ok(rows
            .iter()
            .map(|row| (row.get_string(0), row.get_string(1)))
            .collect())
    }

    pub fn store_local_embedding(
        &self,
        hash: &str,
        vector: &[i8; 256],
        bits: &[u8; 32],
    ) -> Result<(), String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bytes: Vec<u8> = vector.iter().map(|v| *v as u8).collect();
        guard.conn.execute("UPDATE _vapor_vec_index SET model_id = 'embeddinggemma-2', vec_int8 = ?1, vec_bits = ?2
                WHERE content_sha256 = ?3 AND model_id = 'vapor-hash-256d-v1'",
            &[SqlVal::from(bytes),SqlVal::from(bits.to_vec()),SqlVal::from(hash)])?;
        Ok(())
    }

    fn search_in_vector_space(
        &self,
        project: Option<&str>,
        query: &str,
        query_int8: &[i8; 256],
        query_bits: &[u8; 32],
        limit: usize,
        model: &str,
    ) -> Result<Vec<HybridSearchHit>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT doc_id, kind, project, title, body, is_kept_decision, vec_int8, vec_bits, model_id
             FROM _vapor_vec_index WHERE (?1 IS NULL OR project = ?1)",
            &[project.filter(|p|!p.trim().is_empty()).map(SqlVal::from).unwrap_or(SqlVal::Null)])?;

        let mut docs = Vec::with_capacity(rows.len());
        for row in rows {
            let raw_i8 = row.get_blob(6);
            let raw_bits = row.get_blob(7);
            if raw_i8.len() != 256 || raw_bits.len() != 32 {
                continue;
            }
            let mut vec_int8 = [0i8; 256];
            for (i, &b) in raw_i8.iter().enumerate() {
                vec_int8[i] = b as i8;
            }
            let mut vec_bits = [0u8; 32];
            vec_bits.copy_from_slice(&raw_bits);
            docs.push(IndexedDoc {
                doc_id: row.get_string(0),
                kind: row.get_string(1),
                project: row.get_string(2),
                title: row.get_string(3),
                body: row.get_string(4),
                is_kept_decision: row.get_i64(5) != 0,
                query_space: row.get_string(8) == model,
                vec_int8,
                vec_bits,
            });
        }

        let mut fts_ids = Vec::new();
        if guard.fts5_enabled
            && let Some(fts_expr) = build_fts5_match_query(query)
        {
            let fts_rows = match project.filter(|p| !p.trim().is_empty()) {
                Some(proj) => guard
                    .conn
                    .query(
                        "SELECT doc_id FROM _vapor_search_fts
                         WHERE _vapor_search_fts MATCH ?1 AND project = ?2
                         ORDER BY bm25(_vapor_search_fts) LIMIT ?3",
                        &[
                            SqlVal::from(fts_expr),
                            SqlVal::from(proj),
                            SqlVal::from((limit * 4).max(32) as i64),
                        ],
                    )
                    .unwrap_or_default(),
                None => guard
                    .conn
                    .query(
                        "SELECT doc_id FROM _vapor_search_fts
                         WHERE _vapor_search_fts MATCH ?1
                         ORDER BY bm25(_vapor_search_fts) LIMIT ?2",
                        &[
                            SqlVal::from(fts_expr),
                            SqlVal::from((limit * 4).max(32) as i64),
                        ],
                    )
                    .unwrap_or_default(),
            };
            fts_ids.extend(fts_rows.into_iter().map(|r| r.get_string(0)));
        }

        Ok(fuse_two_pass_and_fts(
            &docs, &fts_ids, query_int8, query_bits, limit,
        ))
    }

    // -------------------------------------------------------------------------
    // First-Party Vapor Forum Engine (plugin_forum__*)
    // -------------------------------------------------------------------------

    /// Creates a new Forum thread + initial post (or appends a post to an existing `thread_id`).
    pub fn forum_post(
        &self,
        project: &str,
        thread_id: Option<&str>,
        title: &str,
        author: &str,
        body: &str,
        now_secs: u64,
    ) -> Result<(ForumThread, ForumPost), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        forum_mutation(&mut guard, |guard| {
            let now_ms = now_secs.saturating_mul(1000).max(now_ms_system());
            let hlc_thread = guard.stamp(now_ms)?;
            let tid = match thread_id.filter(|s| !s.trim().is_empty()) {
                Some(existing) => existing.to_string(),
                None => format!("thr-{}", hlc_thread.as_str()),
            };

            let existing_thread = guard.conn.query(
            "SELECT id, project, title, status, created_by, created_at_secs FROM plugin_forum__threads WHERE id = ?1",
            &[SqlVal::from(tid.as_str())],
        )?;

            let thread = if let Some(row) = existing_thread.first() {
                let t = ForumThread {
                    id: row.get_string(0),
                    project: row.get_string(1),
                    title: row.get_string(2),
                    status: row.get_string(3),
                    created_by: row.get_string(4),
                    created_at_secs: row.get_u64(5),
                    updated_at_secs: now_secs,
                };
                let mut env = serde_json::to_value(&t).unwrap_or_default();
                scrub_secrets(&mut env);
                guard.conn.execute(
                "UPDATE plugin_forum__threads SET updated_at_secs = ?2, hlc = ?3, envelope_json = ?4 WHERE id = ?1",
                &[
                    SqlVal::from(t.id.as_str()),
                    SqlVal::from(now_secs),
                    SqlVal::from(hlc_thread.as_str()),
                    SqlVal::from(env.to_string()),
                ],
            )?;
                t
            } else {
                if thread_id.is_some() {
                    return Err("thread not found".into());
                }
                let clean_title = if title.trim().is_empty() {
                    body.lines()
                        .next()
                        .unwrap_or("Discussion")
                        .chars()
                        .take(64)
                        .collect()
                } else {
                    title.trim().to_string()
                };
                let t = ForumThread {
                    id: tid.clone(),
                    project: project.to_string(),
                    title: clean_title,
                    status: "open".to_string(),
                    created_by: author.to_string(),
                    created_at_secs: now_secs,
                    updated_at_secs: now_secs,
                };
                let mut env = serde_json::to_value(&t).unwrap_or_default();
                scrub_secrets(&mut env);
                guard.conn.execute(
                "INSERT INTO plugin_forum__threads (id, project, title, status, created_by, hlc, envelope_json, created_at_secs, updated_at_secs)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                &[
                    SqlVal::from(t.id.as_str()),
                    SqlVal::from(t.project.as_str()),
                    SqlVal::from(t.title.as_str()),
                    SqlVal::from(t.status.as_str()),
                    SqlVal::from(t.created_by.as_str()),
                    SqlVal::from(hlc_thread.as_str()),
                    SqlVal::from(env.to_string()),
                    SqlVal::from(t.created_at_secs),
                    SqlVal::from(t.updated_at_secs),
                ],
            )?;
                t
            };

            let hlc_post = guard.stamp(now_ms)?;
            let post_id = format!("post-{}", hlc_post.as_str());
            let (clean_body, _) = scrub_text_secrets(body);
            let post = ForumPost {
                facets: Default::default(),
                id: post_id,
                thread_id: thread.id.clone(),
                project: thread.project.clone(),
                author: author.to_string(),
                body: clean_body,
                created_at_secs: now_secs,
            };
            let mut post_env = serde_json::to_value(&post).unwrap_or_default();
            scrub_secrets(&mut post_env);
            guard.conn.execute(
            "INSERT INTO plugin_forum__posts (id, thread_id, project, author, body, hlc, envelope_json, created_at_secs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            &[
                SqlVal::from(post.id.as_str()),
                SqlVal::from(post.thread_id.as_str()),
                SqlVal::from(post.project.as_str()),
                SqlVal::from(post.author.as_str()),
                SqlVal::from(post.body.as_str()),
                SqlVal::from(hlc_post.as_str()),
                SqlVal::from(post_env.to_string()),
                SqlVal::from(post.created_at_secs),
            ],
        )?;

            index_doc_locked(
                &guard.conn,
                guard.fts5_enabled,
                &format!("forum_post:{}", post.id),
                "forum_post",
                &post.project,
                &thread.title,
                &post.body,
                false,
            )?;
            Ok((thread, post))
        })
    }

    /// Claims or updates a fenced Forum task (`fence = current_fence + 1`), recording advisory
    /// file paths and dependencies while reporting overlapping active claims in the same project.
    #[allow(clippy::too_many_arguments)]
    pub fn forum_claim_task(
        &self,
        project: &str,
        task_id: &str,
        title: &str,
        assignee: &str,
        advisory_paths: &[String],
        depends_on: &[String],
        now_secs: u64,
    ) -> Result<ForumClaimOutcome, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = (now_secs.saturating_mul(1000)).max(now_ms_system());
        let hlc = guard.stamp(now_ms)?;

        guard.conn.with_tx(|conn| {
        let cur_fence = conn
            .query(
                "SELECT fence FROM plugin_forum__tasks WHERE id = ?1",
                &[SqlVal::from(task_id)],
            )?
            .first()
            .map(|r| r.get_i64(0))
            .unwrap_or(0);
        let next_fence = cur_fence + 1;

        // Check advisory path overlaps against other claimed tasks in this project.
        let peer_rows = conn.query(
            "SELECT id, advisory_paths_json FROM plugin_forum__tasks
             WHERE project = ?1 AND id != ?2 AND status = 'claimed'",
            &[SqlVal::from(project), SqlVal::from(task_id)],
        )?;
        let mut overlapping_tasks = Vec::new();
        for row in peer_rows {
            let peer_paths: Vec<String> =
                serde_json::from_str(&row.get_string(1)).unwrap_or_default();
            if paths_overlap(advisory_paths, &peer_paths) {
                overlapping_tasks.push(row.get_string(0));
            }
        }

        let task = ForumTask {
            id: task_id.to_string(),
            project: project.to_string(),
            title: title.to_string(),
            status: "claimed".to_string(),
            assignee: Some(assignee.to_string()),
            fence: next_fence,
            advisory_paths: advisory_paths.to_vec(),
            depends_on: depends_on.to_vec(),
            updated_at_secs: now_secs,
        };
        let paths_json =
            serde_json::to_string(&task.advisory_paths).unwrap_or_else(|_| "[]".into());
        let mut env = serde_json::to_value(&task).unwrap_or_default();
        scrub_secrets(&mut env);

        conn.execute(
            "INSERT INTO plugin_forum__tasks
             (id, project, title, status, assignee, fence, advisory_paths_json, hlc, envelope_json, updated_at_secs)
             VALUES (?1, ?2, ?3, 'claimed', ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(id) DO UPDATE SET
               project = excluded.project,
               title = excluded.title,
               status = excluded.status,
               assignee = excluded.assignee,
               fence = excluded.fence,
               advisory_paths_json = excluded.advisory_paths_json,
               hlc = excluded.hlc,
               envelope_json = excluded.envelope_json,
               updated_at_secs = excluded.updated_at_secs",
            &[
                SqlVal::from(task.id.as_str()),
                SqlVal::from(task.project.as_str()),
                SqlVal::from(task.title.as_str()),
                SqlVal::from(assignee),
                SqlVal::from(next_fence),
                SqlVal::from(paths_json),
                SqlVal::from(hlc.as_str()),
                SqlVal::from(env.to_string()),
                SqlVal::from(now_secs),
            ],
        )?;

        conn.execute(
            "DELETE FROM plugin_forum__task_deps WHERE task_id = ?1",
            &[SqlVal::from(task.id.as_str())],
        )?;
        for dep in depends_on {
            conn.execute(
                "INSERT OR IGNORE INTO plugin_forum__task_deps (task_id, depends_on_id, hlc) VALUES (?1, ?2, ?3)",
                &[
                    SqlVal::from(task.id.as_str()),
                    SqlVal::from(dep.as_str()),
                    SqlVal::from(hlc.as_str()),
                ],
            )?;
        }

        Ok(ForumClaimOutcome {
            task,
            overlapping_tasks,
        })
        })
    }

    /// Asks a peer `agent` or `owner` question in `@vapor/forum`.
    pub fn forum_ask_question(
        &self,
        project: &str,
        audience: ForumQuestionAudience,
        author: &str,
        question: &str,
        now_secs: u64,
    ) -> Result<ForumQuestion, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let hlc = guard.stamp(now_secs.saturating_mul(1000).max(now_ms_system()))?;
        let fts5_enabled = guard.fts5_enabled;
        guard.conn.with_tx(|conn| {
        let qid = format!("q-{}", hlc.as_str());
        let (clean_q, _) = scrub_text_secrets(question);
        let rec = ForumQuestion {
            id: qid,
            project: project.to_string(),
            audience,
            author: author.to_string(),
            question: clean_q,
            answer: None,
            answered_by: None,
            promoted_decision_id: None,
            created_at_secs: now_secs,
            updated_at_secs: now_secs,
        };
        let aud_str = match audience {
            ForumQuestionAudience::Agent => "agent",
            ForumQuestionAudience::Owner => "owner",
        };
        let mut env = serde_json::to_value(&rec).unwrap_or_default();
        scrub_secrets(&mut env);
        conn.execute(
            "INSERT INTO plugin_forum__questions
             (id, project, audience, author, question, answer, answered_by, promoted_decision_id, hlc, envelope_json, created_at_secs, updated_at_secs)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL, ?6, ?7, ?8, ?8)",
            &[
                SqlVal::from(rec.id.as_str()),
                SqlVal::from(rec.project.as_str()),
                SqlVal::from(aud_str),
                SqlVal::from(rec.author.as_str()),
                SqlVal::from(rec.question.as_str()),
                SqlVal::from(hlc.as_str()),
                SqlVal::from(env.to_string()),
                SqlVal::from(now_secs),
            ],
        )?;
        index_doc_locked(
            conn,
            fts5_enabled,
            &format!("forum_question:{}", rec.id),
            "forum_question",
            &rec.project,
            &rec.question,
            &rec.question,
            false,
        )?;
        Ok(rec)
        })
    }

    /// Answers a Forum question, optionally promoting the Q&A into a `kept` architectural decision
    /// in a single atomic action!
    pub fn forum_answer_question(
        &self,
        question_id: &str,
        answered_by: &str,
        answer: &str,
        promote_to_kept_decision: bool,
        now_secs: u64,
    ) -> Result<(ForumQuestion, Option<ForumDecision>), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        forum_mutation(&mut guard, |guard| {
            let rows = guard.conn.query(
            "SELECT project, audience, author, question, created_at_secs, answer FROM plugin_forum__questions WHERE id = ?1",
            &[SqlVal::from(question_id)],
        )?;
            let Some(row) = rows.first() else {
                return Err("question not found".to_string());
            };
            if !row.get_string(5).is_empty() {
                return Err("question already answered".into());
            }
            let project = row.get_string(0);
            let audience = if row.get_string(1) == "owner" {
                ForumQuestionAudience::Owner
            } else {
                ForumQuestionAudience::Agent
            };
            let author = row.get_string(2);
            let question_text = row.get_string(3);
            let created_at_secs = row.get_u64(4);

            let now_ms = now_secs.saturating_mul(1000).max(now_ms_system());
            let (clean_ans, _) = scrub_text_secrets(answer);

            let promoted = if promote_to_kept_decision {
                Some(insert_decision_locked(
                    guard,
                    &project,
                    &question_text,
                    &clean_ans,
                    ForumDecisionStatus::Kept,
                    answered_by,
                    now_secs,
                    now_ms,
                )?)
            } else {
                None
            };

            let hlc = guard.stamp(now_ms)?;
            let updated = ForumQuestion {
                id: question_id.to_string(),
                project: project.clone(),
                audience,
                author,
                question: question_text.clone(),
                answer: Some(clean_ans.clone()),
                answered_by: Some(answered_by.to_string()),
                promoted_decision_id: promoted.as_ref().map(|d| d.id.clone()),
                created_at_secs,
                updated_at_secs: now_secs,
            };
            let mut env = serde_json::to_value(&updated).unwrap_or_default();
            scrub_secrets(&mut env);
            guard.conn.execute(
            "UPDATE plugin_forum__questions
             SET answer = ?2, answered_by = ?3, promoted_decision_id = ?4, hlc = ?5, envelope_json = ?6, updated_at_secs = ?7
             WHERE id = ?1",
            &[
                SqlVal::from(question_id),
                SqlVal::from(clean_ans.as_str()),
                SqlVal::from(answered_by),
                SqlVal::from(updated.promoted_decision_id.clone()),
                SqlVal::from(hlc.as_str()),
                SqlVal::from(env.to_string()),
                SqlVal::from(now_secs),
            ],
        )?;

            index_doc_locked(
                &guard.conn,
                guard.fts5_enabled,
                &format!("forum_question:{question_id}"),
                "forum_question",
                &project,
                &question_text,
                &format!("{question_text}\n{clean_ans}"),
                false,
            )?;

            Ok((updated, promoted))
        })
    }

    /// Records a `@vapor/forum` architectural decision (`proposed` | `kept` | `retired`).
    pub fn forum_decide(
        &self,
        project: &str,
        title: &str,
        summary: &str,
        status: ForumDecisionStatus,
        author: &str,
        now_secs: u64,
    ) -> Result<ForumDecision, String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now_ms = (now_secs.saturating_mul(1000)).max(now_ms_system());
        insert_decision_locked(
            &mut guard, project, title, summary, status, author, now_secs, now_ms,
        )
    }

    /// Loads the complete [`ForumSnapshot`] for `project` (or all projects when `project` is empty).
    pub fn forum_snapshot(&self, project: &str) -> Result<ForumSnapshot, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let filter_all = project.trim().is_empty() || project == "*";

        let thread_rows = if filter_all {
            guard.conn.query(
                "SELECT id, project, title, status, created_by, created_at_secs, updated_at_secs
                 FROM plugin_forum__threads ORDER BY updated_at_secs DESC LIMIT 100",
                &[],
            )?
        } else {
            guard.conn.query(
                "SELECT id, project, title, status, created_by, created_at_secs, updated_at_secs
                 FROM plugin_forum__threads WHERE project = ?1 ORDER BY updated_at_secs DESC LIMIT 100",
                &[SqlVal::from(project)],
            )?
        };
        let threads: Vec<ForumThread> = thread_rows
            .into_iter()
            .map(|r| ForumThread {
                id: r.get_string(0),
                project: r.get_string(1),
                title: r.get_string(2),
                status: r.get_string(3),
                created_by: r.get_string(4),
                created_at_secs: r.get_u64(5),
                updated_at_secs: r.get_u64(6),
            })
            .collect();

        let post_rows = if filter_all {
            guard.conn.query(
                "SELECT id, thread_id, project, author, body, created_at_secs
                 FROM plugin_forum__posts ORDER BY created_at_secs ASC LIMIT 200",
                &[],
            )?
        } else {
            guard.conn.query(
                "SELECT id, thread_id, project, author, body, created_at_secs
                 FROM plugin_forum__posts WHERE project = ?1 ORDER BY created_at_secs ASC LIMIT 200",
                &[SqlVal::from(project)],
            )?
        };
        let mut posts: Vec<ForumPost> = post_rows
            .into_iter()
            .map(|r| ForumPost {
                facets: Default::default(),
                id: r.get_string(0),
                thread_id: r.get_string(1),
                project: r.get_string(2),
                author: r.get_string(3),
                body: r.get_string(4),
                created_at_secs: r.get_u64(5),
            })
            .collect();

        let mut facets = facets::read_many(&guard.conn, "forum_post", posts.iter().map(|p| &p.id))?;
        for post in &mut posts {
            post.facets = facets.remove(&post.id).unwrap_or_default();
        }

        let task_rows = if filter_all {
            guard.conn.query(
                "SELECT id, project, title, status, assignee, fence, advisory_paths_json, updated_at_secs
                 FROM plugin_forum__tasks ORDER BY updated_at_secs DESC LIMIT 100",
                &[],
            )?
        } else {
            guard.conn.query(
                "SELECT id, project, title, status, assignee, fence, advisory_paths_json, updated_at_secs
                 FROM plugin_forum__tasks WHERE project = ?1 ORDER BY updated_at_secs DESC LIMIT 100",
                &[SqlVal::from(project)],
            )?
        };
        let mut tasks = Vec::with_capacity(task_rows.len());
        for r in task_rows {
            let tid = r.get_string(0);
            let deps = guard
                .conn
                .query(
                    "SELECT depends_on_id FROM plugin_forum__task_deps WHERE task_id = ?1 ORDER BY depends_on_id ASC",
                    &[SqlVal::from(tid.as_str())],
                )?
                .into_iter()
                .map(|d| d.get_string(0))
                .collect();
            let advisory_paths: Vec<String> =
                serde_json::from_str(&r.get_string(6)).unwrap_or_default();
            tasks.push(ForumTask {
                id: tid,
                project: r.get_string(1),
                title: r.get_string(2),
                status: r.get_string(3),
                assignee: r.get_opt_string(4),
                fence: r.get_i64(5),
                advisory_paths,
                depends_on: deps,
                updated_at_secs: r.get_u64(7),
            });
        }

        let q_rows = if filter_all {
            guard.conn.query(
                "SELECT id, project, audience, author, question, answer, answered_by, promoted_decision_id, created_at_secs, updated_at_secs
                 FROM plugin_forum__questions ORDER BY updated_at_secs DESC LIMIT 100",
                &[],
            )?
        } else {
            guard.conn.query(
                "SELECT id, project, audience, author, question, answer, answered_by, promoted_decision_id, created_at_secs, updated_at_secs
                 FROM plugin_forum__questions WHERE project = ?1 ORDER BY updated_at_secs DESC LIMIT 100",
                &[SqlVal::from(project)],
            )?
        };
        let questions: Vec<ForumQuestion> = q_rows
            .into_iter()
            .map(|r| ForumQuestion {
                id: r.get_string(0),
                project: r.get_string(1),
                audience: if r.get_string(2) == "owner" {
                    ForumQuestionAudience::Owner
                } else {
                    ForumQuestionAudience::Agent
                },
                author: r.get_string(3),
                question: r.get_string(4),
                answer: r.get_opt_string(5),
                answered_by: r.get_opt_string(6),
                promoted_decision_id: r.get_opt_string(7),
                created_at_secs: r.get_u64(8),
                updated_at_secs: r.get_u64(9),
            })
            .collect();

        let unanswered_owner_questions = questions
            .iter()
            .filter(|q| q.audience == ForumQuestionAudience::Owner && q.answer.is_none())
            .count();

        let d_rows = if filter_all {
            guard.conn.query(
                "SELECT id, project, title, summary, status, author, created_at_secs, updated_at_secs
                 FROM plugin_forum__decisions ORDER BY updated_at_secs DESC LIMIT 100",
                &[],
            )?
        } else {
            guard.conn.query(
                "SELECT id, project, title, summary, status, author, created_at_secs, updated_at_secs
                 FROM plugin_forum__decisions WHERE project = ?1 ORDER BY updated_at_secs DESC LIMIT 100",
                &[SqlVal::from(project)],
            )?
        };
        let decisions: Vec<ForumDecision> = d_rows
            .into_iter()
            .map(|r| ForumDecision {
                id: r.get_string(0),
                project: r.get_string(1),
                title: r.get_string(2),
                summary: r.get_string(3),
                status: match r.get_string(4).as_str() {
                    "kept" => ForumDecisionStatus::Kept,
                    "retired" => ForumDecisionStatus::Retired,
                    _ => ForumDecisionStatus::Proposed,
                },
                author: r.get_string(5),
                created_at_secs: r.get_u64(6),
                updated_at_secs: r.get_u64(7),
            })
            .collect();

        Ok(ForumSnapshot {
            project: project.to_string(),
            threads,
            posts,
            tasks,
            questions,
            decisions,
            unanswered_owner_questions,
        })
    }

    /// Builds a token-budgeted `prime(project, max_tokens)` Markdown briefing prioritizing
    /// `kept` decisions, open questions, active fenced tasks, and recent discussion threads.
    pub fn forum_prime(
        &self,
        project: &str,
        max_tokens: usize,
    ) -> Result<ForumPrimeContext, String> {
        let snap = self.forum_snapshot(project)?;
        let budget_tokens = max_tokens.max(32);
        let char_budget = budget_tokens.saturating_mul(4);

        let mut sections: Vec<String> = Vec::new();
        sections.push(format!("# Vapor Forum Prime — `{}`", snap.project));

        let kept: Vec<&ForumDecision> = snap
            .decisions
            .iter()
            .filter(|d| d.status == ForumDecisionStatus::Kept)
            .collect();
        if !kept.is_empty() {
            let mut block = String::from("## Kept Decisions\n");
            for d in &kept {
                block.push_str(&format!("- **{}**: {}\n", d.title, d.summary));
            }
            sections.push(block);
        }

        let open_qs: Vec<&ForumQuestion> = snap
            .questions
            .iter()
            .filter(|q| q.answer.is_none())
            .collect();
        if !open_qs.is_empty() {
            let mut block = String::from("## Open Questions\n");
            for q in &open_qs {
                let tag = match q.audience {
                    ForumQuestionAudience::Owner => "owner",
                    ForumQuestionAudience::Agent => "peer",
                };
                block.push_str(&format!("- [{}] ({}) {}\n", tag, q.author, q.question));
            }
            sections.push(block);
        }

        let active_tasks: Vec<&ForumTask> = snap
            .tasks
            .iter()
            .filter(|t| t.status == "claimed" || t.status == "in_progress")
            .collect();
        if !active_tasks.is_empty() {
            let mut block = String::from("## Active Fenced Claims\n");
            for t in &active_tasks {
                let who = t.assignee.as_deref().unwrap_or("unassigned");
                let paths = if t.advisory_paths.is_empty() {
                    String::new()
                } else {
                    format!(" paths=[{}]", t.advisory_paths.join(", "))
                };
                block.push_str(&format!(
                    "- `{}` ({}, fence={}): {}{}\n",
                    t.id, who, t.fence, t.title, paths
                ));
            }
            sections.push(block);
        }

        if !snap.threads.is_empty() {
            let mut block = String::from("## Recent Threads\n");
            for thr in snap.threads.iter().take(5) {
                block.push_str(&format!("- `{}` [{}]: {}\n", thr.id, thr.status, thr.title));
            }
            sections.push(block);
        }

        let mut markdown = String::new();
        for sec in sections {
            if markdown.len() + sec.len() < char_budget {
                if !markdown.is_empty() {
                    markdown.push('\n');
                }
                markdown.push_str(sec.trim_end());
                markdown.push('\n');
            } else {
                let remaining = char_budget.saturating_sub(markdown.len());
                if remaining > 16 {
                    let clipped: String = sec.chars().take(remaining - 4).collect();
                    markdown.push_str(&clipped);
                    markdown.push_str("...\n");
                }
                break;
            }
        }

        let estimated_tokens = markdown.len().div_ceil(4);
        Ok(ForumPrimeContext {
            project: snap.project,
            max_tokens: budget_tokens,
            estimated_tokens,
            markdown,
            kept_decisions: kept.len(),
            open_owner_questions: snap.unanswered_owner_questions,
            active_tasks: active_tasks.len(),
        })
    }

    // -------------------------------------------------------------------------
    // Signed Plugin Registry (_vapor_plugins)
    // -------------------------------------------------------------------------

    /// Verifies an Ed25519-signed `.vpkg` plugin bundle, checks permission scope diffs against any
    /// previously approved installation, and persists it in `_vapor_plugins` once approved.
    #[allow(clippy::too_many_arguments)]
    pub fn install_signed_plugin(
        &self,
        plugin_id: &str,
        version: &str,
        signer_pubkey_hex: &str,
        signature_hex: &str,
        source_ts: &str,
        requested_permissions: &PluginPermissions,
        approve_new_permissions: bool,
        now_secs: u64,
    ) -> Result<(RegisteredPluginRecord, PermissionDiff), String> {
        let package = SignedPackage {
            id: plugin_id.into(),
            version: version.into(),
            permissions: requested_permissions.clone(),
            source: source_ts.into(),
            signature: signature_hex.into(),
        };
        let bytes = serde_json::to_vec(&package).map_err(|e| e.to_string())?;
        self.install_signed_package(&bytes, signer_pubkey_hex, approve_new_permissions, now_secs)
    }

    /// Lists all registered `.vpkg` / TS plugins persisted in `_vapor_plugins`.
    pub fn list_registered_plugins(&self) -> Result<Vec<RegisteredPluginRecord>, String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rows = guard.conn.query(
            "SELECT plugin_id, version, signer_pubkey_hex, signature_hex, permissions_json, approved_permissions_json, source_ts, enabled, installed_at_secs
             FROM _vapor_plugins ORDER BY plugin_id ASC",
            &[],
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(RegisteredPluginRecord {
                plugin_id: r.get_string(0),
                version: r.get_string(1),
                signer_pubkey_hex: r.get_string(2),
                signature_hex: r.get_string(3),
                permissions: serde_json::from_str(&r.get_string(4)).unwrap_or_default(),
                approved_permissions: serde_json::from_str(&r.get_string(5)).unwrap_or_default(),
                source_ts: r.get_opt_string(6),
                enabled: r.get_i64(7) != 0,
                installed_at_secs: r.get_u64(8),
            });
        }
        Ok(out)
    }
}

// =============================================================================
// Internal Helpers
// =============================================================================

fn get_task_locked(conn: &SqliteConn, id: &str) -> Result<Option<TaskRecord>, String> {
    let rows = conn.query(
        "SELECT record_json, facets_json FROM core_tasks WHERE id = ?1 AND deleted = 0",
        &[SqlVal::from(id)],
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let mut rec: TaskRecord =
        serde_json::from_str(&row.get_string(0)).map_err(|e| format!("corrupt TaskRecord: {e}"))?;
    if let Ok(facets) = serde_json::from_str::<BTreeMap<String, Value>>(&row.get_string(1))
        && !facets.is_empty()
    {
        rec.facets = facets;
    }
    Ok(Some(rec))
}

fn upsert_task_locked(
    guard: &mut StoreInner,
    task: &TaskRecord,
    requested_fence: i64,
    now_ms: u64,
) -> Result<(), String> {
    guard.conn.with_tx(|conn| {
        let stamp = guard.stamp(now_ms)?;
        write_task(conn, guard.fts5_enabled, stamp, task, requested_fence)
    })
}

fn write_task(
    conn: &SqliteConn,
    fts_enabled: bool,
    hlc: HlcStamp,
    task: &TaskRecord,
    requested_fence: i64,
) -> Result<(), String> {
    let existing = conn.query(
        "SELECT record_json, field_hlcs_json, fence, deleted FROM core_tasks WHERE id = ?1",
        &[SqlVal::from(task.id.as_str())],
    )?;

    let mut new_val = serde_json::to_value(task).map_err(|e| e.to_string())?;
    let mut field_hlcs: BTreeMap<String, HlcStamp> = existing
        .first()
        .and_then(|r| serde_json::from_str(&r.get_string(1)).ok())
        .unwrap_or_default();
    let prev_fence = existing.first().map(|r| r.get_i64(2)).unwrap_or(0);
    let fence = prev_fence.max(requested_fence);

    // Compute changed top-level fields relative to previous row, and merge any pending outbox changed_cols.
    let mut changed_set: BTreeSet<String> = BTreeSet::new();
    if let Some(pending) = conn
        .query(
            "SELECT changed_cols_json FROM _vapor_outbox WHERE namespace = 'core' AND table_name = 'core_tasks' AND pk = ?1",
            &[SqlVal::from(task.id.as_str())],
        )?
        .first()
        && let Ok(cols) = serde_json::from_str::<Vec<String>>(&pending.get_string(0))
    {
        changed_set.extend(cols);
    }

    let prev_obj = existing
        .first()
        .and_then(|r| serde_json::from_str::<Value>(&r.get_string(0)).ok());
    if let Some(previous) = &prev_obj
        && let Ok(typed) = serde_json::from_value::<TaskRecord>(previous.clone())
        && let (Some(projected), Some(raw), Some(next)) = (
            serde_json::to_value(typed)
                .ok()
                .and_then(|v| v.as_object().cloned()),
            previous.as_object(),
            new_val.as_object_mut(),
        )
    {
        for (key, value) in raw {
            if !projected.contains_key(key) && !key.starts_with('_') {
                next.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
    }
    if prev_obj.as_ref() == Some(&new_val) && prev_fence == fence && existing[0].get_i64(3) == 0 {
        return Ok(());
    }
    if let (Some(previous), Some(next)) = (
        prev_obj.as_ref().and_then(Value::as_object),
        new_val.as_object(),
    ) {
        for key in previous.keys().filter(|k| !next.contains_key(*k)) {
            changed_set.insert(key.clone());
            field_hlcs.insert(key.clone(), hlc.clone());
        }
    }
    if let Some(obj) = new_val.as_object() {
        for (k, v) in obj {
            let differed = match prev_obj.as_ref().and_then(Value::as_object) {
                Some(old) => old.get(k) != Some(v),
                None => true,
            };
            if differed {
                changed_set.insert(k.clone());
                field_hlcs.insert(k.clone(), hlc.clone());
            }
        }
    }
    if changed_set.is_empty() {
        changed_set.insert("updated_at_secs".to_string());
        field_hlcs.insert("updated_at_secs".to_string(), hlc.clone());
    }

    let record_json = serde_json::to_string(&new_val).map_err(|e| e.to_string())?;
    let facets_json = serde_json::to_string(&task.facets).map_err(|e| e.to_string())?;
    let field_hlcs_json = serde_json::to_string(&field_hlcs).map_err(|e| e.to_string())?;
    let changed_cols: Vec<String> = changed_set.into_iter().collect();
    let changed_cols_json = serde_json::to_string(&changed_cols).map_err(|e| e.to_string())?;

    // Outbound envelope is scrubbed before entering SQLite triggers / _vapor_outbox.
    scrub_secrets(&mut new_val);
    let envelope_json = {
        if let Some(object) = new_val.as_object_mut() {
            object.remove("pid");
            object.insert(
                "_col_hlcs".into(),
                serde_json::to_value(&field_hlcs).map_err(|e| e.to_string())?,
            );
        }
        serde_json::to_string(&new_val).map_err(|e| e.to_string())?
    };

    conn.execute(
        "INSERT INTO core_tasks
         (id, record_json, facets_json, field_hlcs_json, hlc, fence, changed_cols_json, envelope_json, updated_at_secs, deleted)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0)
         ON CONFLICT(id) DO UPDATE SET
           record_json = excluded.record_json,
           facets_json = excluded.facets_json,
           field_hlcs_json = excluded.field_hlcs_json,
           hlc = excluded.hlc,
           fence = excluded.fence,
           changed_cols_json = excluded.changed_cols_json,
           envelope_json = excluded.envelope_json,
           updated_at_secs = excluded.updated_at_secs,
           deleted = 0",
        &[
            SqlVal::from(task.id.as_str()),
            SqlVal::from(record_json),
            SqlVal::from(facets_json),
            SqlVal::from(field_hlcs_json),
            SqlVal::from(hlc.as_str()),
            SqlVal::from(fence),
            SqlVal::from(changed_cols_json),
            SqlVal::from(envelope_json),
            SqlVal::from(task.updated_at_secs),
        ],
    )?;

    index_doc_locked(
        conn,
        fts_enabled,
        &format!("task:{}", task.id),
        "task",
        &task.project,
        &task.title,
        &format!("{}\n{}", task.prompt, task.headline),
        false,
    )?;

    Ok(())
}

fn apply_change(
    conn: &SqliteConn,
    fts5_enabled: bool,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let mut hydrated;
    let ch = if ch
        .envelope
        .as_object()
        .is_some_and(|fields| fields.values().any(|v| v.get("_vapor_blob").is_some()))
    {
        hydrated = ch.clone();
        for field in hydrated
            .envelope
            .as_object_mut()
            .into_iter()
            .flat_map(|fields| fields.values_mut())
        {
            if let Some(reference) = sync_blobs::JsonBlob::from_value(field)? {
                let blob = conn.query(
                    "SELECT data FROM _vapor_blobs WHERE sha256=?1 AND bytes=?2",
                    &[
                        SqlVal::from(reference.sha256.as_str()),
                        SqlVal::from(reference.bytes as i64),
                    ],
                )?;
                let bytes = blob
                    .first()
                    .ok_or("missing verified JSON blob")?
                    .get_blob(0);
                *field = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            }
        }
        &hydrated
    } else {
        ch
    };
    if ch.namespace == "core" && ch.table == "core_record_facets" {
        return facets::apply(conn, ch, report);
    }
    let known_forum = ch.namespace == "plugin:forum"
        && matches!(
            ch.table.as_str(),
            "threads" | "posts" | "tasks" | "questions" | "decisions"
        );
    if ch.namespace == "core" && ch.table == "core_plugins" {
        return offers::apply(conn, ch);
    }
    let core_task = ch.namespace == "core" && ch.table == "core_tasks";
    if ch.op == "delete" || (!known_forum && !core_task) {
        conn.execute(
                            "INSERT INTO _vapor_sync_envelopes(namespace,table_name,pk,server_seq,hlc,fence,op,envelope_json,col_hlcs)
                             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                             ON CONFLICT(namespace,table_name,pk) DO UPDATE SET
                                 server_seq=excluded.server_seq,hlc=excluded.hlc,fence=excluded.fence,
                                 op=excluded.op,envelope_json=excluded.envelope_json,col_hlcs=excluded.col_hlcs
                             WHERE excluded.server_seq > _vapor_sync_envelopes.server_seq",
                            &[SqlVal::from(ch.namespace.as_str()),SqlVal::from(ch.table.as_str()),SqlVal::from(ch.pk.as_str()),
                                SqlVal::from(ch.server_seq),SqlVal::from(ch.hlc.as_str()),SqlVal::from(ch.fence),
                                SqlVal::from(ch.op.as_str()),SqlVal::from(ch.envelope.to_string()),SqlVal::from(serde_json::to_string(&ch.col_hlcs).map_err(|e|e.to_string())?)],
                        )?;
    }
    if ch.op == "upsert" && (known_forum || core_task) {
        let deleted = conn.query(
            "SELECT 1 FROM _vapor_sync_envelopes WHERE namespace=?1 AND table_name=?2 AND pk=?3
                             AND op='delete' AND (fence>?4 OR (fence=?4 AND hlc>=?5))",
            &[
                SqlVal::from(ch.namespace.as_str()),
                SqlVal::from(ch.table.as_str()),
                SqlVal::from(ch.pk.as_str()),
                SqlVal::from(ch.fence),
                SqlVal::from(ch.hlc.as_str()),
            ],
        )?;
        if !deleted.is_empty() {
            return Ok(());
        }
    }
    if known_forum && ch.op == "delete" {
        // The table name is from the strict five-value match above.
        let eligible = if ch.table == "tasks" {
            "(fence < ?3 OR (fence=?3 AND hlc<=?2))"
        } else {
            "hlc<=?2"
        };
        let mut parameters = vec![SqlVal::from(ch.pk.as_str()), SqlVal::from(ch.hlc.as_str())];
        if ch.table == "tasks" {
            parameters.push(SqlVal::from(ch.fence));
        }
        let count = conn.execute(
            &format!(
                "DELETE FROM plugin_forum__{} WHERE id=?1 AND {eligible}",
                ch.table
            ),
            &parameters,
        )?;
        if count > 0 {
            if let Some(kind) = ch.table.strip_suffix('s') {
                remove_doc_index_locked(conn, fts5_enabled, &format!("forum_{kind}:{}", ch.pk))?;
            }
            conn.execute(
                "DELETE FROM _vapor_forum_fields WHERE table_name=?1 AND pk=?2",
                &[
                    SqlVal::from(ch.table.as_str()),
                    SqlVal::from(ch.pk.as_str()),
                ],
            )?;
            report.applied_rows += 1;
        }
        return Ok(());
    }
    let merged;
    let ch = if known_forum && ch.op == "upsert" && ch.table != "posts" {
        merged = forum_merge::merge(conn, ch)?;
        &merged
    } else {
        ch
    };
    match (ch.namespace.as_str(), ch.table.as_str()) {
        ("core", "core_tasks") => {
            apply_remote_core_task(conn, fts5_enabled, ch, report)?;
        }
        ("plugin:forum", "threads") => {
            apply_remote_forum_thread(conn, fts5_enabled, ch, report)?;
        }
        ("plugin:forum", "posts") => {
            apply_remote_forum_post(conn, fts5_enabled, ch, report)?;
        }
        ("plugin:forum", "tasks") => {
            apply_remote_forum_task(conn, ch, report)?;
        }
        ("plugin:forum", "questions") => {
            apply_remote_forum_question(conn, fts5_enabled, ch, report)?;
        }
        ("plugin:forum", "decisions") => {
            apply_remote_forum_decision(conn, fts5_enabled, ch, report)?;
        }
        _ => {}
    }

    Ok(())
}

fn apply_remote_core_task(
    conn: &SqliteConn,
    fts5_enabled: bool,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let existing = conn.query(
        "SELECT record_json, field_hlcs_json, hlc, fence, deleted FROM core_tasks WHERE id = ?1",
        &[SqlVal::from(ch.pk.as_str())],
    )?;

    if ch.op == "delete" {
        if let Some(row) = existing.first() {
            let local_hlc = HlcStamp(row.get_string(2));
            let local_fence = row.get_i64(3);
            if ch.fence < local_fence || (ch.fence == local_fence && ch.hlc < local_hlc) {
                report.skipped_stale_fields += 1;
                return Ok(());
            }
        }
        conn.execute(
            "INSERT INTO core_tasks (id, record_json, facets_json, field_hlcs_json, hlc, fence, changed_cols_json, envelope_json, updated_at_secs, deleted)
             VALUES (?1, '{}', '{}', '{}', ?2, ?3, '[\"deleted\"]', '{}', 0, 1)
             ON CONFLICT(id) DO UPDATE SET deleted = 1, hlc = excluded.hlc, fence = MAX(core_tasks.fence, excluded.fence)",
            &[
                SqlVal::from(ch.pk.as_str()),
                SqlVal::from(ch.hlc.as_str()),
                SqlVal::from(ch.fence),
            ],
        )?;
        remove_doc_index_locked(conn, fts5_enabled, &format!("task:{}", ch.pk))?;
        report.applied_rows += 1;
        return Ok(());
    }

    let remote_obj = ch.envelope.as_object().ok_or("invalid remote task")?;
    if remote_obj.get("id").and_then(Value::as_str) != Some(&ch.pk) {
        return Err("remote task key mismatch".into());
    }

    if let Some(row) = existing.first()
        && row.get_i64(4) == 0
        && let Ok(mut local_val) = serde_json::from_str::<Value>(&row.get_string(0))
        && let Some(local_obj) = local_val.as_object_mut()
    {
        let mut field_hlcs: BTreeMap<String, HlcStamp> =
            serde_json::from_str(&row.get_string(1)).unwrap_or_default();
        let row_hlc = HlcStamp(row.get_string(2));
        let local_fence = row.get_i64(3);

        let candidate_cols: Vec<String> = if ch.changed_cols.is_empty() {
            remote_obj
                .keys()
                .chain(ch.col_hlcs.keys())
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        } else {
            ch.changed_cols.clone()
        };

        let mut any_applied = false;
        for col in candidate_cols {
            if col == "pid" || col == "id" || col.starts_with('_') {
                continue;
            }
            let field_stamp = ch.col_hlcs.get(&col).unwrap_or(&ch.hlc);
            let is_fenced_col = matches!(
                col.as_str(),
                "account_id" | "session_id" | "state" | "host_id"
            );
            if is_fenced_col && ch.fence < local_fence {
                report.skipped_stale_fields += 1;
                continue;
            }
            let cur_field_hlc = field_hlcs.get(&col).unwrap_or(&row_hlc);
            let wins = if is_fenced_col && ch.fence > local_fence {
                true
            } else {
                field_stamp > cur_field_hlc
            };
            if wins {
                if let Some(rv) = remote_obj.get(&col).filter(|v| !v.is_null()) {
                    local_obj.insert(col.clone(), rv.clone());
                } else {
                    local_obj.remove(&col);
                }
                field_hlcs.insert(col, field_stamp.clone());
                any_applied = true;
            } else {
                report.skipped_stale_fields += 1;
            }
        }

        if !any_applied {
            return Ok(());
        }

        let record_json = serde_json::to_string(&local_val).map_err(|e| e.to_string())?;
        let merged_task: TaskRecord = serde_json::from_value(local_val)
            .map_err(|e| format!("merged remote TaskRecord invalid: {e}"))?;

        let facets_json = serde_json::to_string(&merged_task.facets).map_err(|e| e.to_string())?;
        let field_hlcs_json = serde_json::to_string(&field_hlcs).map_err(|e| e.to_string())?;
        let next_hlc = if ch.hlc > row_hlc { &ch.hlc } else { &row_hlc };
        let next_fence = local_fence.max(ch.fence);

        conn.execute(
            "UPDATE core_tasks
             SET record_json = ?2, facets_json = ?3, field_hlcs_json = ?4, hlc = ?5, fence = ?6, updated_at_secs = ?7, deleted = 0
             WHERE id = ?1",
            &[
                SqlVal::from(merged_task.id.as_str()),
                SqlVal::from(record_json),
                SqlVal::from(facets_json),
                SqlVal::from(field_hlcs_json),
                SqlVal::from(next_hlc.as_str()),
                SqlVal::from(next_fence),
                SqlVal::from(merged_task.updated_at_secs),
            ],
        )?;
        index_doc_locked(
            conn,
            fts5_enabled,
            &format!("task:{}", merged_task.id),
            "task",
            &merged_task.project,
            &merged_task.title,
            &format!("{}\n{}", merged_task.prompt, merged_task.headline),
            false,
        )?;
        report.applied_rows += 1;
    } else {
        if let Some(row) = existing.first()
            && (ch.fence < row.get_i64(3)
                || (ch.fence == row.get_i64(3) && ch.hlc.as_str() <= row.get_string(2).as_str()))
        {
            return Ok(());
        }
        let mut remote_task =
            serde_json::from_value::<TaskRecord>(ch.envelope.clone()).map_err(|e| e.to_string())?;
        if remote_task.id != ch.pk {
            return Err("remote task key mismatch".into());
        }
        remote_task.pid = None;
        let mut field_hlcs = BTreeMap::new();
        for k in remote_obj.keys() {
            field_hlcs.insert(k.clone(), ch.col_hlcs.get(k).unwrap_or(&ch.hlc).clone());
        }
        let mut remote_record = ch.envelope.clone();
        if let Some(raw) = remote_record.as_object_mut() {
            raw.retain(|key, _| !key.starts_with('_'));
            raw.insert("pid".into(), Value::Null);
        }
        let record_json = serde_json::to_string(&remote_record).map_err(|e| e.to_string())?;
        let facets_json = serde_json::to_string(&remote_task.facets).map_err(|e| e.to_string())?;
        let field_hlcs_json = serde_json::to_string(&field_hlcs).map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO core_tasks (id, record_json, facets_json, field_hlcs_json, hlc, fence, changed_cols_json, envelope_json, updated_at_secs, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, '[]', '{}', ?7, 0)
             ON CONFLICT(id) DO UPDATE SET
               record_json = excluded.record_json,
               facets_json = excluded.facets_json,
               field_hlcs_json = excluded.field_hlcs_json,
               hlc = excluded.hlc,
               fence = MAX(core_tasks.fence, excluded.fence),
               updated_at_secs = excluded.updated_at_secs,
               deleted = 0",
            &[
                SqlVal::from(remote_task.id.as_str()),
                SqlVal::from(record_json),
                SqlVal::from(facets_json),
                SqlVal::from(field_hlcs_json),
                SqlVal::from(ch.hlc.as_str()),
                SqlVal::from(ch.fence),
                SqlVal::from(remote_task.updated_at_secs),
            ],
        )?;
        index_doc_locked(
            conn,
            fts5_enabled,
            &format!("task:{}", remote_task.id),
            "task",
            &remote_task.project,
            &remote_task.title,
            &format!("{}\n{}", remote_task.prompt, remote_task.headline),
            false,
        )?;
        report.applied_rows += 1;
    }

    Ok(())
}

fn apply_remote_forum_thread(
    conn: &SqliteConn,
    _fts5_enabled: bool,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let t = serde_json::from_value::<ForumThread>(ch.envelope.clone())
        .map_err(|e| format!("invalid Forum change: {e}"))?;
    if t.id != ch.pk {
        return Err("Forum key mismatch".into());
    }
    if let Some(row) = conn
        .query(
            "SELECT hlc FROM plugin_forum__threads WHERE id = ?1",
            &[SqlVal::from(t.id.as_str())],
        )?
        .first()
        && ch.hlc < HlcStamp(row.get_string(0))
    {
        report.skipped_stale_fields += 1;
        return Ok(());
    }
    conn.execute(
        "INSERT INTO plugin_forum__threads (id, project, title, status, created_by, hlc, envelope_json, created_at_secs, updated_at_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
           project = excluded.project,
           title = excluded.title,
           status = excluded.status,
           hlc = excluded.hlc,
           envelope_json = excluded.envelope_json,
           updated_at_secs = excluded.updated_at_secs",
        &[
            SqlVal::from(t.id.as_str()),
            SqlVal::from(t.project.as_str()),
            SqlVal::from(t.title.as_str()),
            SqlVal::from(t.status.as_str()),
            SqlVal::from(t.created_by.as_str()),
            SqlVal::from(ch.hlc.as_str()),
            SqlVal::from(ch.envelope.to_string()),
            SqlVal::from(t.created_at_secs),
            SqlVal::from(t.updated_at_secs),
        ],
    )?;
    report.applied_rows += 1;
    Ok(())
}

fn apply_remote_forum_post(
    conn: &SqliteConn,
    fts5_enabled: bool,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let p = serde_json::from_value::<ForumPost>(ch.envelope.clone())
        .map_err(|e| format!("invalid Forum change: {e}"))?;
    if p.id != ch.pk {
        return Err("Forum key mismatch".into());
    }
    conn.execute(
        "INSERT OR IGNORE INTO plugin_forum__posts (id, thread_id, project, author, body, hlc, envelope_json, created_at_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        &[
            SqlVal::from(p.id.as_str()),
            SqlVal::from(p.thread_id.as_str()),
            SqlVal::from(p.project.as_str()),
            SqlVal::from(p.author.as_str()),
            SqlVal::from(p.body.as_str()),
            SqlVal::from(ch.hlc.as_str()),
            SqlVal::from(ch.envelope.to_string()),
            SqlVal::from(p.created_at_secs),
        ],
    )?;
    index_doc_locked(
        conn,
        fts5_enabled,
        &format!("forum_post:{}", p.id),
        "forum_post",
        &p.project,
        &p.thread_id,
        &p.body,
        false,
    )?;
    report.applied_rows += 1;
    Ok(())
}

fn apply_remote_forum_task(
    conn: &SqliteConn,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let t = serde_json::from_value::<ForumTask>(ch.envelope.clone())
        .map_err(|e| format!("invalid Forum change: {e}"))?;
    if t.id != ch.pk {
        return Err("Forum key mismatch".into());
    }
    let remote_fence = ch.fence.max(t.fence);
    if let Some(row) = conn
        .query(
            "SELECT fence, hlc FROM plugin_forum__tasks WHERE id = ?1",
            &[SqlVal::from(t.id.as_str())],
        )?
        .first()
    {
        let local_fence = row.get_i64(0);
        let local_hlc = HlcStamp(row.get_string(1));
        if remote_fence < local_fence || (remote_fence == local_fence && ch.hlc < local_hlc) {
            report.skipped_stale_fields += 1;
            return Ok(());
        }
    }
    let paths_json = serde_json::to_string(&t.advisory_paths).unwrap_or_else(|_| "[]".into());
    conn.execute(
        "INSERT INTO plugin_forum__tasks (id, project, title, status, assignee, fence, advisory_paths_json, hlc, envelope_json, updated_at_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
           project = excluded.project,
           title = excluded.title,
           status = excluded.status,
           assignee = excluded.assignee,
           fence = excluded.fence,
           advisory_paths_json = excluded.advisory_paths_json,
           hlc = excluded.hlc,
           envelope_json = excluded.envelope_json,
           updated_at_secs = excluded.updated_at_secs",
        &[
            SqlVal::from(t.id.as_str()),
            SqlVal::from(t.project.as_str()),
            SqlVal::from(t.title.as_str()),
            SqlVal::from(t.status.as_str()),
            SqlVal::from(t.assignee.clone()),
            SqlVal::from(remote_fence),
            SqlVal::from(paths_json),
            SqlVal::from(ch.hlc.as_str()),
            SqlVal::from(ch.envelope.to_string()),
            SqlVal::from(t.updated_at_secs),
        ],
    )?;
    report.applied_rows += 1;
    Ok(())
}

fn apply_remote_forum_question(
    conn: &SqliteConn,
    fts5_enabled: bool,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let q = serde_json::from_value::<ForumQuestion>(ch.envelope.clone())
        .map_err(|e| format!("invalid Forum change: {e}"))?;
    if q.id != ch.pk {
        return Err("Forum key mismatch".into());
    }
    if let Some(row) = conn
        .query(
            "SELECT hlc FROM plugin_forum__questions WHERE id = ?1",
            &[SqlVal::from(q.id.as_str())],
        )?
        .first()
        && ch.hlc < HlcStamp(row.get_string(0))
    {
        report.skipped_stale_fields += 1;
        return Ok(());
    }
    let aud_str = match q.audience {
        ForumQuestionAudience::Owner => "owner",
        ForumQuestionAudience::Agent => "agent",
    };
    conn.execute(
        "INSERT INTO plugin_forum__questions
         (id, project, audience, author, question, answer, answered_by, promoted_decision_id, hlc, envelope_json, created_at_secs, updated_at_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET
           answer = excluded.answer,
           answered_by = excluded.answered_by,
           promoted_decision_id = excluded.promoted_decision_id,
           hlc = excluded.hlc,
           envelope_json = excluded.envelope_json,
           updated_at_secs = excluded.updated_at_secs",
        &[
            SqlVal::from(q.id.as_str()),
            SqlVal::from(q.project.as_str()),
            SqlVal::from(aud_str),
            SqlVal::from(q.author.as_str()),
            SqlVal::from(q.question.as_str()),
            SqlVal::from(q.answer.clone()),
            SqlVal::from(q.answered_by.clone()),
            SqlVal::from(q.promoted_decision_id.clone()),
            SqlVal::from(ch.hlc.as_str()),
            SqlVal::from(ch.envelope.to_string()),
            SqlVal::from(q.created_at_secs),
            SqlVal::from(q.updated_at_secs),
        ],
    )?;
    let body = match &q.answer {
        Some(a) => format!("{}\n{a}", q.question),
        None => q.question.clone(),
    };
    index_doc_locked(
        conn,
        fts5_enabled,
        &format!("forum_question:{}", q.id),
        "forum_question",
        &q.project,
        &q.question,
        &body,
        false,
    )?;
    report.applied_rows += 1;
    Ok(())
}

fn apply_remote_forum_decision(
    conn: &SqliteConn,
    fts5_enabled: bool,
    ch: &SyncChange,
    report: &mut ApplySyncReport,
) -> Result<(), String> {
    let d = serde_json::from_value::<ForumDecision>(ch.envelope.clone())
        .map_err(|e| format!("invalid Forum change: {e}"))?;
    if d.id != ch.pk {
        return Err("Forum key mismatch".into());
    }
    if let Some(row) = conn
        .query(
            "SELECT hlc FROM plugin_forum__decisions WHERE id = ?1",
            &[SqlVal::from(d.id.as_str())],
        )?
        .first()
        && ch.hlc < HlcStamp(row.get_string(0))
    {
        report.skipped_stale_fields += 1;
        return Ok(());
    }
    let status_str = match d.status {
        ForumDecisionStatus::Proposed => "proposed",
        ForumDecisionStatus::Kept => "kept",
        ForumDecisionStatus::Retired => "retired",
    };
    conn.execute(
        "INSERT INTO plugin_forum__decisions
         (id, project, title, summary, status, author, hlc, envelope_json, created_at_secs, updated_at_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
           title = excluded.title,
           summary = excluded.summary,
           status = excluded.status,
           hlc = excluded.hlc,
           envelope_json = excluded.envelope_json,
           updated_at_secs = excluded.updated_at_secs",
        &[
            SqlVal::from(d.id.as_str()),
            SqlVal::from(d.project.as_str()),
            SqlVal::from(d.title.as_str()),
            SqlVal::from(d.summary.as_str()),
            SqlVal::from(status_str),
            SqlVal::from(d.author.as_str()),
            SqlVal::from(ch.hlc.as_str()),
            SqlVal::from(ch.envelope.to_string()),
            SqlVal::from(d.created_at_secs),
            SqlVal::from(d.updated_at_secs),
        ],
    )?;
    index_doc_locked(
        conn,
        fts5_enabled,
        &format!("forum_decision:{}", d.id),
        "forum_decision",
        &d.project,
        &d.title,
        &d.summary,
        d.status == ForumDecisionStatus::Kept,
    )?;
    report.applied_rows += 1;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_decision_locked(
    guard: &mut StoreInner,
    project: &str,
    title: &str,
    summary: &str,
    status: ForumDecisionStatus,
    author: &str,
    now_secs: u64,
    now_ms: u64,
) -> Result<ForumDecision, String> {
    let hlc = guard.stamp(now_ms)?;
    let did = format!("dec-{}", hlc.as_str());
    let (clean_title, _) = scrub_text_secrets(title);
    let (clean_summary, _) = scrub_text_secrets(summary);
    let rec = ForumDecision {
        id: did,
        project: project.to_string(),
        title: clean_title,
        summary: clean_summary,
        status,
        author: author.to_string(),
        created_at_secs: now_secs,
        updated_at_secs: now_secs,
    };
    let status_str = match status {
        ForumDecisionStatus::Proposed => "proposed",
        ForumDecisionStatus::Kept => "kept",
        ForumDecisionStatus::Retired => "retired",
    };
    let mut env = serde_json::to_value(&rec).unwrap_or_default();
    scrub_secrets(&mut env);
    guard.conn.execute(
        "INSERT INTO plugin_forum__decisions
         (id, project, title, summary, status, author, hlc, envelope_json, created_at_secs, updated_at_secs)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        &[
            SqlVal::from(rec.id.as_str()),
            SqlVal::from(rec.project.as_str()),
            SqlVal::from(rec.title.as_str()),
            SqlVal::from(rec.summary.as_str()),
            SqlVal::from(status_str),
            SqlVal::from(rec.author.as_str()),
            SqlVal::from(hlc.as_str()),
            SqlVal::from(env.to_string()),
            SqlVal::from(now_secs),
        ],
    )?;
    index_doc_locked(
        &guard.conn,
        guard.fts5_enabled,
        &format!("forum_decision:{}", rec.id),
        "forum_decision",
        &rec.project,
        &rec.title,
        &rec.summary,
        status == ForumDecisionStatus::Kept,
    )?;
    Ok(rec)
}

#[allow(clippy::too_many_arguments)]
fn index_doc_locked(
    conn: &SqliteConn,
    fts5_enabled: bool,
    doc_id: &str,
    kind: &str,
    project: &str,
    title: &str,
    body: &str,
    is_kept_decision: bool,
) -> Result<(), String> {
    let combined = format!("{title}\n{body}");
    let content_sha = hex_encode(&Sha256::digest(
        format!("{doc_id}\0{is_kept_decision}\0{combined}").as_bytes(),
    ));
    // Task snapshots are written repeatedly even when the searchable content is unchanged.
    // Keep an existing document embedding when its indexed fields still match.
    if !conn.query("SELECT 1 FROM _vapor_vec_index WHERE content_sha256 = ?1 AND kind = ?2 AND project = ?3
            AND title = ?4 AND body = ?5 LIMIT 1",
        &[SqlVal::from(content_sha.as_str()),SqlVal::from(kind),SqlVal::from(project),SqlVal::from(title),SqlVal::from(body)])?.is_empty() {
        return Ok(());
    }
    let (vec_i8, vec_bits) = embed_text_256d(&combined);
    let raw_i8: Vec<u8> = vec_i8.iter().map(|&x| x as u8).collect();

    conn.execute(
        "DELETE FROM _vapor_vec_index WHERE doc_id = ?1",
        &[SqlVal::from(doc_id)],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO _vapor_vec_index
         (content_sha256, doc_id, kind, project, title, body, is_kept_decision, model_id, vec_int8, vec_bits)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'vapor-hash-256d-v1', ?8, ?9)",
        &[
            SqlVal::from(content_sha),
            SqlVal::from(doc_id),
            SqlVal::from(kind),
            SqlVal::from(project),
            SqlVal::from(title),
            SqlVal::from(body),
            SqlVal::from(is_kept_decision),
            SqlVal::from(raw_i8),
            SqlVal::from(vec_bits.to_vec()),
        ],
    )?;

    if fts5_enabled {
        let _ = conn.execute(
            "DELETE FROM _vapor_search_fts WHERE doc_id = ?1",
            &[SqlVal::from(doc_id)],
        );
        let _ = conn.execute(
            "INSERT INTO _vapor_search_fts (doc_id, kind, project, title, body) VALUES (?1, ?2, ?3, ?4, ?5)",
            &[
                SqlVal::from(doc_id),
                SqlVal::from(kind),
                SqlVal::from(project),
                SqlVal::from(title),
                SqlVal::from(body),
            ],
        );
    }
    Ok(())
}

fn remove_doc_index_locked(
    conn: &SqliteConn,
    fts5_enabled: bool,
    doc_id: &str,
) -> Result<(), String> {
    conn.execute(
        "DELETE FROM _vapor_vec_index WHERE doc_id = ?1",
        &[SqlVal::from(doc_id)],
    )?;
    if fts5_enabled {
        let _ = conn.execute(
            "DELETE FROM _vapor_search_fts WHERE doc_id = ?1",
            &[SqlVal::from(doc_id)],
        );
    }
    Ok(())
}

fn build_fts5_match_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|t| !t.is_empty())
        .take(12)
        .map(|t| format!("\"{}\"*", t.replace('"', "")))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

fn paths_overlap(a: &[String], b: &[String]) -> bool {
    let norm = |s: &str| s.trim().trim_matches('/').to_string();
    for pa in a {
        let na = norm(pa);
        if na.is_empty() {
            continue;
        }
        for pb in b {
            let nb = norm(pb);
            if nb.is_empty() {
                continue;
            }
            if na == nb || na.starts_with(&format!("{nb}/")) || nb.starts_with(&format!("{na}/")) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use vapor_proto::{ProviderKind, TaskOrigin, TaskState};

    #[test]
    fn imported_media_stays_local_and_is_found_using_its_model_vector() {
        let db = VaporStore::open_in_memory("device").unwrap();
        let vector = [17; 256];
        let bits = [255; 32];
        for title in ["initial.png", "renamed.png"] {
            db.index_local_media("sample", "image", "design", title, &vector, &bits)
                .unwrap();
        }
        let hits = db
            .hybrid_search_with_embedding(Some("design"), "map of the coast", &vector, &bits, 8)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(
            (&*hits[0].doc_id, &*hits[0].title),
            ("media:sample", "renamed.png")
        );
        assert!(db.pending_embeddings(None, 8).unwrap().is_empty());
        assert_eq!(db.outbox_len().unwrap(), 0);
    }

    fn sample_task(id: &str, title: &str, updated_at: u64) -> TaskRecord {
        TaskRecord {
            id: id.to_string(),
            prompt: format!("implement {title}"),
            title: title.to_string(),
            provider: ProviderKind::Claude,
            cwd: "/Users/dev/src/vapor".to_string(),
            project: "vapor".to_string(),
            rex_session: "vapor".to_string(),
            rex_window: Some("main".to_string()),
            rex_block: Some("blk-1".to_string()),
            account_id: None,
            session_id: None,
            pid: None,
            state: TaskState::Working,
            headline: "Working".to_string(),
            created_at_secs: 1_765_000_000,
            updated_at_secs: updated_at,
            host_id: None,
            tier: None,
            model: None,
            attention: None,
            origin: TaskOrigin::Dispatch,
            title_pinned: false,
            facets: BTreeMap::new(),
        }
    }

    #[test]
    fn history_filters_full_rows_previews_and_continuations_by_durable_host_origin() {
        let db = VaporStore::open_in_memory("mac-a").unwrap();
        let mut owned = sample_task("a-new", "owned", 10);
        owned.host_id = Some(vapor_proto::HostId("mac-a".into()));
        db.upsert_task(&owned).unwrap();
        db.upsert_task(&sample_task("legacy-a", "old local", 8))
            .unwrap();
        let mut foreign = sample_task("b-large", "foreign", 11);
        foreign.host_id = Some(vapor_proto::HostId("mac-b".into()));
        db.upsert_task(&foreign).unwrap();
        // Opaque facets trigger the bounded preview without changing the real index.
        {
            let db = db.inner.lock().unwrap();
            db.conn.execute("UPDATE core_tasks SET facets_json=json_object('opaque',?1) WHERE id IN ('a-new','b-large')", &[SqlVal::from("x".repeat(100_000))]).unwrap();
        }
        let legacy_b = sample_task("legacy-b", "foreign legacy", 12);
        let stamp = HlcStamp::format(1000, 0, &hlc::normalize_device_hex16("mac-b"));
        let change: SyncChange = serde_json::from_value(serde_json::json!({
            "serverSeq":1,"namespace":"core","table":"core_tasks","pk":legacy_b.id,"op":"upsert",
            "hlc":stamp,"envelope":legacy_b
        }))
        .unwrap();
        db.apply_remote_changes(&[change], 1).unwrap();
        let own = db
            .task_history("mac-a", true, None, 1, &[], |_| true)
            .unwrap();
        assert_eq!(own.preview_ids, ["a-new"]);
        assert_eq!(own.tasks[0]["host_id"], "mac-a");
        assert_eq!(own.next_cursor.as_ref().unwrap().id, "a-new");
        let end = db
            .task_history("mac-a", true, own.next_cursor.as_ref(), 1, &[], |_| true)
            .unwrap();
        assert_eq!(end.tasks[0]["id"], "legacy-a");
        assert!(end.next_cursor.is_none());
        let mobile = db
            .task_history("mac-a", false, None, 10, &[], |_| true)
            .unwrap();
        assert_eq!(mobile.tasks.len(), 1);
        let other = db
            .task_history("mac-b", true, None, 10, &[], |_| true)
            .unwrap();
        assert_eq!(other.preview_ids, ["b-large"]);
        assert_eq!(other.tasks.len(), 1);
        assert!(other.next_cursor.is_none());
    }

    #[test]
    fn older_unicode_identifiers_survive_history_continuations() {
        let db = VaporStore::open_in_memory("historical-id").unwrap();
        let long = "界".repeat(500);
        db.upsert_task(&sample_task(&long, "old host session", 200))
            .unwrap();
        db.upsert_task(&sample_task("other", "older", 100)).unwrap();
        let first = db
            .task_history("historical-id", true, None, 1, &[], |_| true)
            .unwrap();
        let cursor = first.next_cursor.unwrap();
        assert_eq!(cursor.id, long);
        let next = db
            .task_history("historical-id", true, Some(&cursor), 1, &[], |_| true)
            .unwrap();
        assert_eq!(next.tasks[0]["id"], "other");
    }

    #[test]
    fn history_admits_bounded_source_bytes_across_large_nonmatching_rows() {
        let db = VaporStore::open_in_memory("history-source").unwrap();
        for n in 0..20 {
            let row = sample_task(
                &format!("session-{n:02}"),
                if n == 1 { "needle" } else { "ordinary" },
                n,
            );
            db.upsert_task(&row).unwrap();
            // Model existing opaque plugin facets without paying to sync/index a multi-MiB test
            // fixture. Ordinary tasks and their actual search-document projections are created above.
            let facet = if n % 3 == 0 { 192 * 1024 } else { 80 * 1024 };
            db.inner
                .lock()
                .unwrap()
                .conn
                .execute(
                    "UPDATE core_tasks SET facets_json=json_object('payload',?2) WHERE id=?1",
                    &[SqlVal::from(row.id), SqlVal::from("x".repeat(facet))],
                )
                .unwrap();
        }
        let terms = vec!["needle".into()];
        let first = db
            .task_history("history-source", true, None, 25, &terms, |t| {
                t.title == "needle"
            })
            .unwrap();
        assert!(first.tasks.is_empty());
        let cursor = first
            .next_cursor
            .expect("source cap reached before exhausting all rows");
        let second = db
            .task_history("history-source", true, Some(&cursor), 25, &terms, |t| {
                t.title == "needle"
            })
            .unwrap();
        assert_eq!(second.tasks[0]["id"], "session-01");
        assert!(second.next_cursor.is_none());
    }

    #[test]
    fn large_history_preview_preserves_durable_prompt_and_next_page() {
        let db = VaporStore::open_in_memory("large-history").unwrap();
        let mut huge = sample_task("long", "long", 200);
        huge.prompt = "界".repeat(200_000);
        db.upsert_task(&huge).unwrap();
        db.upsert_task(&sample_task("ordinary", "old", 100))
            .unwrap();
        let page = db
            .task_history("large-history", true, None, 1, &[], |_| true)
            .unwrap();
        assert_eq!(page.preview_ids, ["long"]);
        assert!(serde_json::to_vec(&page).unwrap().len() <= 512 * 1024);
        assert_eq!(db.get_task("long").unwrap().unwrap().prompt, huge.prompt);
        let next = db
            .task_history(
                "large-history",
                true,
                page.next_cursor.as_ref(),
                1,
                &[],
                |_| true,
            )
            .unwrap();
        assert_eq!(next.tasks[0]["id"], "ordinary");
    }

    #[test]
    fn history_pages_past_live_cap_with_ties_removals_search_and_resume() {
        let db = VaporStore::open_in_memory("history").unwrap();
        for n in 0..141 {
            db.upsert_task(&sample_task(
                &format!("session-{n:03}"),
                if n == 2 { "needle" } else { "ordinary" },
                100 + n / 100,
            ))
            .unwrap();
        }
        db.remove_task("session-128", 105).unwrap();
        let mut ids = Vec::new();
        let mut cursor = None;
        loop {
            let page = db
                .task_history("history", true, cursor.as_ref(), 19, &[], |_| true)
                .unwrap();
            ids.extend(
                page.tasks
                    .into_iter()
                    .map(|t| t["id"].as_str().unwrap().to_owned()),
            );
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(ids.len(), 140);
        assert_eq!(ids.first().unwrap(), "session-140");
        assert_eq!(ids.last().unwrap(), "session-000");
        assert_eq!(
            ids.iter().collect::<std::collections::HashSet<_>>().len(),
            140
        );
        assert!(!ids.iter().any(|id| id == "session-128"));
        let first = db
            .task_history("history", true, None, 2, &[], |t| t.title == "needle")
            .unwrap();
        assert!(first.tasks.is_empty());
        let next = db
            .task_history("history", true, first.next_cursor.as_ref(), 2, &[], |t| {
                t.title == "needle"
            })
            .unwrap();
        assert_eq!(next.tasks[0]["id"], "session-002");
        assert!(next.next_cursor.is_none());
    }

    #[test]
    fn deferring_a_row_suspends_sync_until_a_replacement_is_available() {
        let db = VaporStore::open_in_memory("hold").unwrap();
        let (thread, _) = db
            .forum_post("project", None, "thread", "author", "body", 1)
            .unwrap();
        for op in db.pending_outbox_ops(2).unwrap() {
            db.defer_oversize_op(op.local_seq).unwrap();
        }
        assert_eq!(db.outbox_len().unwrap(), 2);
        assert!(!db.has_sendable_ops().unwrap());
        db.forum_post(
            "project",
            Some(&thread.id),
            "thread",
            "author",
            "another post",
            2,
        )
        .unwrap();
        assert!(db.has_sendable_ops().unwrap());
        assert!(
            db.pending_outbox_ops(2)
                .unwrap()
                .iter()
                .all(|op| op.local_seq > 2)
        );
    }

    #[test]
    fn opaque_rows_survive_reopen_and_forum_edits_merge_by_field() {
        let temp = std::env::temp_dir().join(format!(
            "vapor-opaque-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let foreign: HlcStamp = HlcStamp("20000000000000001-0000000000000002".into());
        let mut incoming = SyncChange {
            server_seq: 1,
            namespace: "plugin:future".into(),
            table: "records".into(),
            pk: "p".into(),
            op: "upsert".into(),
            hlc: HlcStamp("10000000000000001-0000000000000002".into()),
            fence: 0,
            changed_cols: vec![],
            col_hlcs: BTreeMap::from([("body".into(), foreign.clone())]),
            envelope: serde_json::json!({"body":"retained"}),
            device_id: None,
        };
        {
            let db = VaporStore::open(&temp, "demo").unwrap();
            db.apply_remote_changes(std::slice::from_ref(&incoming), 1)
                .unwrap();
        }
        let db = VaporStore::open(&temp, "demo").unwrap();
        {
            let g = db.inner.lock().unwrap();
            let rows = g
                .conn
                .query(
                    "SELECT envelope_json,col_hlcs FROM _vapor_sync_envelopes WHERE pk='p'",
                    &[],
                )
                .unwrap();
            assert_eq!(rows[0].get_string(0), r#"{"body":"retained"}"#);
            assert!(rows[0].get_string(1).contains(foreign.as_str()));
        }
        let (thread, _) = db
            .forum_post("project", None, "Original", "author", "body", 1)
            .unwrap();
        let before = db
            .pending_outbox_ops(2)
            .unwrap()
            .into_iter()
            .find(|o| o.table == "threads")
            .unwrap();
        incoming.namespace = "plugin:forum".into();
        incoming.table = "threads".into();
        incoming.pk = thread.id;
        incoming.server_seq = 2;
        incoming.envelope = before.envelope.clone();
        incoming.envelope["title"] = "Renamed remotely".into();
        incoming.envelope["status"] = "obsolete".into();
        incoming.col_hlcs = serde_json::from_value(before.envelope["_col_hlcs"].clone()).unwrap();
        incoming.col_hlcs.insert("title".into(), foreign);
        incoming.col_hlcs.insert(
            "status".into(),
            HlcStamp("00000000000000000-0000000000000001".into()),
        );
        db.apply_remote_changes(&[incoming], 2).unwrap();
        let row = &db.forum_snapshot("project").unwrap().threads[0];
        assert_eq!(row.title, "Renamed remotely");
        assert_eq!(row.status, before.envelope["status"]);
        drop(db);
        std::fs::remove_file(temp).unwrap();
    }

    #[test]
    fn semantic_index_never_scores_incompatible_vectors_or_reuses_stale_results() {
        let store = VaporStore::open_in_memory("search-test").unwrap();
        store
            .index_document("one", "post", "demo", "Feline", "The kitten rests.", false)
            .unwrap();
        store
            .index_document(
                "two",
                "post",
                "demo",
                "Rail",
                "A steel freight train.",
                false,
            )
            .unwrap();
        let original = store.pending_embeddings(Some("demo"), 8).unwrap();
        assert_eq!(original.len(), 2);
        store
            .index_document("one", "post", "demo", "Feline", "The cat is asleep.", false)
            .unwrap();
        let mut v = [0i8; 256];
        v[0] = 127;
        let bits = [0x55u8; 32];
        store
            .store_local_embedding(&original[0].0, &v, &bits)
            .unwrap();
        assert_eq!(store.pending_embeddings(Some("demo"), 8).unwrap().len(), 2);
        let selected = store.pending_embeddings(Some("demo"), 1).unwrap();
        store
            .store_local_embedding(&selected[0].0, &v, &bits)
            .unwrap();
        store
            .index_document("one", "post", "demo", "Feline", "The cat is asleep.", false)
            .unwrap();
        assert_eq!(store.pending_embeddings(Some("demo"), 8).unwrap().len(), 1);
        let hits = store
            .hybrid_search_with_embedding(Some("demo"), "unshared words", &v, &bits, 5)
            .unwrap();
        assert_eq!(
            hits.iter().map(|h| h.doc_id.as_str()).collect::<Vec<_>>(),
            vec!["one"]
        );
        // Once upgraded, the document still participates in offline FTS.
        assert_eq!(
            store.hybrid_search(Some("demo"), "Feline", 5).unwrap()[0].doc_id,
            "one"
        );
    }

    #[test]
    fn independent_writers_share_clock_and_ack_cannot_remove_newer_row() {
        let path = std::env::temp_dir().join(format!(
            "vapor-clock-{}-{}.db",
            std::process::id(),
            now_ms_system()
        ));
        let db = VaporStore::open(&path, "same-host").unwrap();
        let second = VaporStore::open(&path, "same-host").unwrap();
        let first = db.next_hlc(10_000).unwrap();
        assert!(second.next_hlc(10).unwrap() > first);
        let mut task = sample_task("local", "old", 1);
        db.upsert_task(&task).unwrap();
        let old = db.pending_outbox_ops(1).unwrap().remove(0);
        task.title = "new".into();
        second.upsert_task(&task).unwrap();
        assert_eq!(db.ack_pushed_ops(old.local_seq).unwrap(), 0);
        let new = second.pending_outbox_ops(1).unwrap().remove(0);
        assert!(new.hlc > old.hlc);
        assert_eq!(new.changed_cols["title"], "new");
        drop(second);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn fifty_rapid_updates_collapse_into_one_outbox_row_and_retain_over_100_tasks() {
        let store = VaporStore::open_in_memory("mac-studio-01").unwrap();

        // 150 distinct tasks must ALL survive (no 100-task amnesia!).
        for i in 0..150 {
            let t = sample_task(&format!("task-{i:03}"), &format!("Task {i}"), 1000 + i);
            store.upsert_task(&t).unwrap();
        }
        assert_eq!(store.list_tasks().unwrap().len(), 150);
        assert_eq!(store.outbox_len().unwrap(), 150);

        // Now hammer task-000 with 50 rapid local updates (including inline secret scrubbing check!).
        for step in 0..50 {
            let mut t = sample_task("task-000", &format!("Refined {step}"), 2000 + step);
            t.headline = format!("Using key sk-ant-api03-secretsecretsecret123456 on step {step}");
            t.facets
                .insert("session-art".into(), serde_json::json!({"step": step}));
            store.upsert_task(&t).unwrap();
        }

        // Still exactly 150 outbox entries (task-000 collapsed 51 writes -> 1 row!).
        assert_eq!(store.outbox_len().unwrap(), 150);
        let ops = store.pending_outbox_ops(200).unwrap();
        let last = ops.last().unwrap();
        assert_eq!(last.pk, "task-000");
        assert!(last.changed_cols.contains_key("title"));
        assert!(last.changed_cols.contains_key("facets"));
        let env_str = last.envelope.to_string();
        assert!(
            !env_str.contains("sk-ant-api03-"),
            "outbound outbox envelope leaked secret: {env_str}"
        );
        assert!(env_str.contains("[REDACTED]"));
        assert!(!env_str.contains("/Users/dev/"));
        assert_eq!(last.envelope["cwd"], "~/src/vapor");
        assert_eq!(
            store.get_task("task-000").unwrap().unwrap().cwd,
            "/Users/dev/src/vapor"
        );
    }

    #[test]
    fn older_client_keeps_unknown_fields_when_editing_a_newer_snapshot() {
        let db = VaporStore::open_in_memory("second-device").unwrap();
        let task = sample_task("cross-version", "Remote", 1);
        let mut envelope = serde_json::to_value(&task).unwrap();
        envelope["future_layout"] = serde_json::json!({"panes":3});
        let change: SyncChange = serde_json::from_value(serde_json::json!({
            "serverSeq":1,"namespace":"core","table":"core_tasks","pk":task.id,"op":"upsert",
            "hlc":"17000000000000000-0000000000000001","envelope":envelope
        }))
        .unwrap();
        db.apply_remote_changes(&[change], 1).unwrap();
        let mut edit = db.get_task("cross-version").unwrap().unwrap();
        edit.title = "Edited locally".into();
        db.upsert_task(&edit).unwrap();
        let op = db.pending_outbox_ops(1).unwrap().remove(0);
        assert_eq!(op.envelope["future_layout"]["panes"], 3);
        assert!(!op.changed_cols.contains_key("future_layout"));
    }

    #[test]
    fn field_level_hlc_lww_and_max_fence_resolve_concurrent_remote_changes() {
        let store_a = VaporStore::open_in_memory("aaaa0000aaaa0000").unwrap();
        let mut base = sample_task("task-sync", "Initial title", 1000);
        base.title_pinned = true;
        store_a.upsert_task_fenced(&base, 2, 1_000_000).unwrap();
        let initial_ops = store_a.pending_outbox_ops(10).unwrap();
        store_a.ack_pushed_ops(initial_ops[0].local_seq).unwrap();
        assert_eq!(store_a.outbox_len().unwrap(), 0);

        // Remote device updates `headline` with newer HLC, while trying to overwrite `state` with stale fence=1.
        let mut remote_env = serde_json::to_value(&base).unwrap();
        remote_env["headline"] = serde_json::json!("Remote finished check");
        remote_env["state"] = serde_json::json!("exited");
        let report = store_a
            .apply_remote_changes(
                &[SyncChange {
                    server_seq: 55,
                    namespace: "core".into(),
                    table: "core_tasks".into(),
                    pk: "task-sync".into(),
                    op: "upsert".into(),
                    hlc: HlcStamp::format(2_000_000, 0, "bbbb1111bbbb1111"),
                    fence: 1, // Stale fence (< 2) for fenced `state` column!
                    changed_cols: vec!["headline".into(), "state".into()],
                    col_hlcs: BTreeMap::new(),
                    envelope: remote_env,
                    device_id: Some("bbbb1111bbbb1111".into()),
                }],
                2_000_005,
            )
            .unwrap();

        assert_eq!(report.applied_rows, 1);
        assert_eq!(report.skipped_stale_fields, 1);
        assert_eq!(store_a.sync_watermark_seq().unwrap(), 55);
        // Remote changes must NEVER re-enter local _vapor_outbox!
        assert_eq!(store_a.outbox_len().unwrap(), 0);

        let merged = store_a.get_task("task-sync").unwrap().unwrap();
        assert_eq!(merged.headline, "Remote finished check");
        assert_eq!(merged.state, TaskState::Working); // Protected by fence=2!
        assert_eq!(merged.title, "Initial title");
    }

    #[test]
    fn forum_promote_decision_hybrid_search_boost_blobs_plugins_and_gc() {
        let store = VaporStore::open_in_memory("dev0123456789abc").unwrap();

        // Forum post + owner question -> one-action answer & promote to kept decision!
        let (_thr, _post) = store
            .forum_post(
                "vapor",
                None,
                "SQLite sync storage strategy",
                "agent-1",
                "Exploring WAL triggers and outbox compaction for D1 sync",
                100,
            )
            .unwrap();
        let q = store
            .forum_ask_question(
                "vapor",
                ForumQuestionAudience::Owner,
                "agent-2",
                "SQLite sync storage strategy for embeddings?",
                105,
            )
            .unwrap();
        assert_eq!(
            store
                .forum_snapshot("vapor")
                .unwrap()
                .unanswered_owner_questions,
            1
        );

        let (_answered, promoted) = store
            .forum_answer_question(
                &q.id,
                "owner",
                "Keep FTS5 and int8 embeddings 100% local in SQLite; never sync shadow FTS5 tables to D1.",
                true,
                110,
            )
            .unwrap();
        let decision = promoted.expect("promoted kept decision");
        assert_eq!(decision.status, ForumDecisionStatus::Kept);
        assert_eq!(
            store
                .forum_snapshot("vapor")
                .unwrap()
                .unanswered_owner_questions,
            0
        );

        // Fenced claim + overlap check.
        let claim1 = store
            .forum_claim_task(
                "vapor",
                "ft-1",
                "Wire SQLite store",
                "worker-b",
                &["crates/vapor-store".into()],
                &[],
                112,
            )
            .unwrap();
        assert_eq!(claim1.task.fence, 1);
        assert!(claim1.overlapping_tasks.is_empty());

        let claim2 = store
            .forum_claim_task(
                "vapor",
                "ft-2",
                "Edit store vectors",
                "worker-c",
                &["crates/vapor-store/src/vectors.rs".into()],
                &[],
                113,
            )
            .unwrap();
        assert_eq!(claim2.overlapping_tasks, vec!["ft-1".to_string()]);

        // Prime context respects token cap and surfaces kept decisions.
        let prime = store.forum_prime("vapor", 180).unwrap();
        assert!(prime.estimated_tokens <= 185);
        assert!(prime.markdown.contains("Kept Decisions"));

        // Hybrid search boosts the kept decision to the top!
        let hits = store
            .hybrid_search(Some("vapor"), "SQLite sync storage embeddings FTS5", 5)
            .unwrap();
        assert!(!hits.is_empty());
        assert!(hits[0].kept_decision_boosted);
        assert_eq!(hits[0].kind, "forum_decision");

        // Blobs + stepped GC.
        let sha = store.put_blob("image/png", b"\x89PNG-mock", 120).unwrap();
        assert_eq!(store.get_blob(&sha).unwrap().unwrap().bytes, 9);
        store.release_blob(&sha).unwrap();
        let gc = store
            .gc_step(999_999, 200, Duration::from_millis(20))
            .unwrap();
        assert_eq!(gc.pruned_blobs, 1);
        assert!(store.get_blob(&sha).unwrap().is_none());

        // Ed25519 signed plugin install + permission diff gating.
        let (pkcs8, pub_hex) = generate_ed25519_keypair().unwrap();
        let ts_src = "export default definePlugin({ id: 'test' });";
        let perms_v1 = PluginPermissions {
            storage: false,
            ui_slots: vec!["session.row.badges".into()],
            ..Default::default()
        };
        let sig_hex =
            sign_plugin_bundle(&pkcs8, "acme/lens", "0.1.0", ts_src.as_bytes(), &perms_v1).unwrap();
        assert!(
            verify_plugin_bundle_ed25519(
                &pub_hex,
                &sig_hex,
                "acme/lens",
                "0.1.0",
                ts_src.as_bytes(),
                &PluginPermissions::default()
            )
            .is_err()
        );
        assert!(
            store
                .install_signed_plugin(
                    "acme/lens",
                    "0.1.0",
                    &pub_hex,
                    &sig_hex,
                    ts_src,
                    &perms_v1,
                    false,
                    130,
                )
                .is_err(),
            "unapproved new scope must require approval"
        );
        let (_, diff_v1) = store
            .install_signed_plugin(
                "acme/lens",
                "0.1.0",
                &pub_hex,
                &sig_hex,
                ts_src,
                &perms_v1,
                true,
                130,
            )
            .unwrap();
        assert!(diff_v1.requires_approval());

        // Upgrading with identical scopes requires zero re-approval!
        let sig_v2 =
            sign_plugin_bundle(&pkcs8, "acme/lens", "0.1.1", ts_src.as_bytes(), &perms_v1).unwrap();
        let (_, diff_v2) = store
            .install_signed_plugin(
                "acme/lens",
                "0.1.1",
                &pub_hex,
                &sig_v2,
                ts_src,
                &perms_v1,
                false,
                135,
            )
            .unwrap();
        assert!(!diff_v2.requires_approval());
    }
}
