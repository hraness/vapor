//! Read-only keyset paging over durable session history. Live pool retention is independent.
use super::{SqlVal, VaporStore, get_task_locked};
use serde::Serialize;
use vapor_proto::TaskRecord;

#[derive(Debug, Clone, Serialize)]
pub struct HistoryCursor {
    /// Decimal text also round-trips through JavaScript relay RPCs.
    pub updated_at_secs: String,
    pub id: String,
}

#[derive(Debug, Default, Serialize)]
pub struct HistoryPage {
    pub tasks: Vec<TaskRecord>,
    pub next_cursor: Option<HistoryCursor>,
    /// Full records still live on the host. A very large row is returned as a labeled preview.
    pub preview_ids: Vec<String>,
}

const WINDOW: usize = 128;
const WIRE_BUDGET: usize = 480 * 1024;

impl VaporStore {
    pub fn task_history(
        &self,
        before: Option<&HistoryCursor>,
        limit: usize,
        matches: impl Fn(&TaskRecord) -> bool,
    ) -> Result<HistoryPage, String> {
        if !(1..=50).contains(&limit) {
            return Err("invalid history limit".into());
        }
        let db = self.inner.lock().unwrap_or_else(|err| err.into_inner());
        let rows = match before {
            Some(cursor) => db.conn.query("SELECT updated_at_secs,id FROM core_tasks WHERE deleted=0 AND (updated_at_secs,id)<(?1,?2) ORDER BY updated_at_secs DESC,id DESC LIMIT ?3", &[
                SqlVal::from(cursor.updated_at_secs.parse::<i64>().map_err(|_| "invalid cursor")?), SqlVal::from(cursor.id.as_str()), SqlVal::from((WINDOW+1) as i64)])?,
            None => db.conn.query("SELECT updated_at_secs,id FROM core_tasks WHERE deleted=0 ORDER BY updated_at_secs DESC,id DESC LIMIT ?1", &[SqlVal::from((WINDOW+1) as i64)])?,
        };
        let mut page = HistoryPage::default();
        let mut bytes = 0;
        for (index, row) in rows.iter().enumerate() {
            if index == WINDOW || page.tasks.len() == limit {
                break;
            }
            let id = row.get_string(1);
            if let Some(mut task) = get_task_locked(&db.conn, &id)?
                && matches(&task)
            {
                let mut size = serde_json::to_vec(&task).map_err(|e| e.to_string())?.len();
                if size > WIRE_BUDGET {
                    // Only the presentation is shortened. The SQLite record and direct task read stay intact.
                    task.facets.clear();
                    for field in [
                        &mut task.title,
                        &mut task.prompt,
                        &mut task.headline,
                        &mut task.project,
                        &mut task.cwd,
                        &mut task.rex_session,
                    ] {
                        let end = field.floor_char_boundary(8192.min(field.len()));
                        field.truncate(end);
                    }
                    task.account_id = None;
                    task.session_id = None;
                    task.rex_window = None;
                    task.rex_block = None;
                    task.model = None;
                    task.attention = None;
                    size = serde_json::to_vec(&task).map_err(|e| e.to_string())?.len();
                    if size > WIRE_BUDGET {
                        return Err("session identity exceeds history transport budget".into());
                    }
                    if bytes + size > WIRE_BUDGET {
                        break;
                    }
                    page.preview_ids.push(id.clone());
                } else if bytes + size > WIRE_BUDGET {
                    break;
                }
                bytes += size;
                page.tasks.push(task);
            }
            page.next_cursor = if index + 1 == rows.len() {
                None
            } else {
                Some(HistoryCursor {
                    updated_at_secs: row.get_i64(0).to_string(),
                    id,
                })
            };
        }
        Ok(page)
    }
}
