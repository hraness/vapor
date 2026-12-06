//! Parameterized SQLite access for the Vapor schema.
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, OpenFlags, ToSql, params_from_iter};
use std::path::Path;

/// Typed SQLite parameter or column value.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlVal {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl SqlVal {
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_blob(&self) -> Option<&[u8]> {
        match self {
            Self::Blob(b) => Some(b.as_slice()),
            _ => None,
        }
    }
}

impl From<i64> for SqlVal {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<u64> for SqlVal {
    fn from(v: u64) -> Self {
        Self::Int(v as i64)
    }
}

impl From<bool> for SqlVal {
    fn from(v: bool) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<&str> for SqlVal {
    fn from(v: &str) -> Self {
        Self::Text(v.to_string())
    }
}

impl From<String> for SqlVal {
    fn from(v: String) -> Self {
        Self::Text(v)
    }
}

impl From<Option<String>> for SqlVal {
    fn from(v: Option<String>) -> Self {
        match v {
            Some(s) => Self::Text(s),
            None => Self::Null,
        }
    }
}

impl From<Vec<u8>> for SqlVal {
    fn from(v: Vec<u8>) -> Self {
        Self::Blob(v)
    }
}

/// Materialized SQLite result row.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlRow(pub Vec<SqlVal>);

impl SqlRow {
    pub fn get_i64(&self, idx: usize) -> i64 {
        self.0.get(idx).and_then(SqlVal::as_i64).unwrap_or(0)
    }

    pub fn get_u64(&self, idx: usize) -> u64 {
        self.get_i64(idx).max(0) as u64
    }

    fn text(&self, idx: usize) -> &str {
        self.0.get(idx).and_then(SqlVal::as_str).unwrap_or_default()
    }

    pub fn get_string(&self, idx: usize) -> String {
        self.text(idx).to_owned()
    }

    /// Decode the stored text in place using the same byte-slice parser as the wire format.
    pub fn json<T: serde::de::DeserializeOwned>(&self, idx: usize) -> serde_json::Result<T> {
        serde_json::from_slice(self.text(idx).as_bytes())
    }

    pub fn get_opt_string(&self, idx: usize) -> Option<String> {
        match self.0.get(idx) {
            Some(SqlVal::Text(s)) => Some(s.clone()),
            _ => None,
        }
    }

    pub fn get_blob(&self, idx: usize) -> Vec<u8> {
        self.0
            .get(idx)
            .and_then(SqlVal::as_blob)
            .map(ToOwned::to_owned)
            .unwrap_or_default()
    }
}

impl ToSql for SqlVal {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self {
            Self::Null => ValueRef::Null,
            Self::Int(n) => ValueRef::Integer(*n),
            Self::Real(n) => ValueRef::Real(*n),
            Self::Text(s) => ValueRef::Text(s.as_bytes()),
            Self::Blob(bytes) => ValueRef::Blob(bytes),
        }))
    }
}
pub struct SqliteConn(Connection);
impl SqliteConn {
    pub fn read_snapshot(&self) -> Result<rusqlite::Transaction<'_>, String> {
        self.0.unchecked_transaction().map_err(|e| e.to_string())
    }

    pub fn read_column(
        &self,
        table: &str,
        column: &str,
        rowid: i64,
    ) -> Result<rusqlite::blob::Blob<'_>, String> {
        self.0
            .blob_open(rusqlite::MAIN_DB, table, column, rowid, true)
            .map_err(|e| e.to_string())
    }

    pub fn open_file(path: &Path) -> Result<Self, String> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            let mut dirs = std::fs::DirBuilder::new();
            dirs.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dirs.mode(0o700);
            }
            dirs.create(parent).map_err(|e| e.to_string())?;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(path).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
        }
        drop(file);
        Self::configure(
            Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| e.to_string())?,
        )
    }
    pub fn open_in_memory() -> Result<Self, String> {
        Self::configure(Connection::open_in_memory().map_err(|e| e.to_string())?)
    }
    fn configure(conn: Connection) -> Result<Self, String> {
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;",
        )
        .map_err(|e| e.to_string())?;
        Ok(Self(conn))
    }
    pub fn exec_batch(&self, sql: &str) -> Result<(), String> {
        self.0.execute_batch(sql).map_err(|e| e.to_string())
    }
    pub fn execute(&self, sql: &str, params: &[SqlVal]) -> Result<usize, String> {
        self.0
            .execute(sql, params_from_iter(params))
            .map_err(|e| e.to_string())
    }
    pub fn query(&self, sql: &str, params: &[SqlVal]) -> Result<Vec<SqlRow>, String> {
        let mut stmt = self.0.prepare(sql).map_err(|e| e.to_string())?;
        let n = stmt.column_count();
        let rows = stmt
            .query_map(params_from_iter(params), |row| {
                (0..n)
                    .map(|i| {
                        Ok(match row.get_ref(i)? {
                            ValueRef::Null => SqlVal::Null,
                            ValueRef::Integer(v) => SqlVal::Int(v),
                            ValueRef::Real(v) => SqlVal::Real(v),
                            ValueRef::Text(_) => SqlVal::Text(row.get(i)?),
                            ValueRef::Blob(bytes) => SqlVal::Blob(bytes.to_vec()),
                        })
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(SqlRow)
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| e.to_string())
    }
    pub fn with_tx<T>(&self, apply: impl FnOnce(&Self) -> Result<T, String>) -> Result<T, String> {
        let tx =
            rusqlite::Transaction::new_unchecked(&self.0, rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| e.to_string())?;
        let result = apply(self)?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(result)
    }
}
