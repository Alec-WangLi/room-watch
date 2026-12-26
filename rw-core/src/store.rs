//! SQLite 存储：一个共享连接（`Db`）承载 `events` 与 `outbox` 两张表，
//! 保证「写事件 + 入 outbox」可走同一事务。
use crate::event::EventRecord;
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use std::path::Path;
use std::sync::{Arc, Mutex};

pub const SCHEMA_VERSION: i64 = 1;

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS events(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    label TEXT NOT NULL DEFAULT '',
    person_id INTEGER,
    cluster_id INTEGER,
    name TEXT,
    hits INTEGER NOT NULL DEFAULT 0,
    snapshot_path TEXT,
    video_path TEXT,
    prompt INTEGER NOT NULL DEFAULT 0,
    meta_json TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts_ms DESC, id DESC);
CREATE TABLE IF NOT EXISTS outbox(
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    event_id INTEGER,
    channel TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    dedup_key TEXT UNIQUE,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_at INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    last_error TEXT NOT NULL DEFAULT '',
    created_ms INTEGER NOT NULL,
    delivered_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_outbox_due ON outbox(status, next_attempt_at, id);
"#;

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

/// 共享连接句柄（Clone = 共享同一 SQLite 连接，串行访问）。
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<Connection>>,
}

impl Db {
    /// 打开/创建数据库文件（自动建父目录），初始化 schema 并校验版本。
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
            }
        }
        let conn = Connection::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
        Self::from_conn(conn, true)
    }

    pub fn open_in_memory() -> Result<Self, String> {
        let conn = Connection::open_in_memory().map_err(e2s)?;
        Self::from_conn(conn, false)
    }

    fn from_conn(conn: Connection, wal: bool) -> Result<Self, String> {
        if wal {
            let _: String = conn
                .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
                .map_err(e2s)?;
        }
        conn.busy_timeout(std::time::Duration::from_millis(5000)).map_err(e2s)?;
        init_schema(&conn)?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)) })
    }

    pub(crate) fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, String> {
        self.conn.lock().map_err(|_| "db mutex poisoned".to_string())
    }

    /// 只读访问。
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T, String>) -> Result<T, String> {
        let guard = self.lock()?;
        f(&guard)
    }

    /// 事务访问：闭包返回 Err 则回滚。
    pub fn with_tx<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T, String>) -> Result<T, String> {
        let mut guard = self.lock()?;
        let tx = guard.transaction().map_err(e2s)?;
        match f(&tx) {
            Ok(v) => {
                tx.commit().map_err(e2s)?;
                Ok(v)
            }
            Err(e) => {
                // tx drop 即回滚
                Err(e)
            }
        }
    }

    pub fn schema_version(&self) -> Result<i64, String> {
        self.with_conn(|c| {
            c.query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get::<_, String>(0))
                .map_err(e2s)?
                .parse::<i64>()
                .map_err(|e| format!("schema_version: {e}"))
        })
    }
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(SCHEMA_SQL).map_err(e2s)?;
    let existing: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key='schema_version'", [], |r| r.get(0))
        .optional()
        .map_err(e2s)?;
    match existing {
        Some(v) => {
            let ver: i64 = v.parse().map_err(|e| format!("schema_version: {e}"))?;
            if ver > SCHEMA_VERSION {
                return Err(format!(
                    "数据库 schema_version={ver} 高于程序支持的 {SCHEMA_VERSION}，请升级程序"
                ));
            }
            if ver < SCHEMA_VERSION {
                return Err(format!("数据库 schema_version={ver} 过旧，需要迁移到 {SCHEMA_VERSION}"));
            }
        }
        None => {
            conn.execute(
                "INSERT INTO meta(key, value) VALUES('schema_version', ?1)",
                params![SCHEMA_VERSION.to_string()],
            )
            .map_err(e2s)?;
        }
    }
    Ok(())
}

impl EventStore {
    pub fn list_recent(&self, limit: usize) -> Result<Vec<EventRecord>, String> {
        self.db.with_conn(|c| {
            let mut stmt = c
                .prepare("SELECT id, ts_ms, kind, label, person_id, cluster_id, name, hits, snapshot_path, video_path, prompt, meta_json FROM events ORDER BY ts_ms DESC, id DESC LIMIT ?1")
                .map_err(e2s)?;
            let rows = stmt
                .query_map(params![limit as i64], row_to_event)
                .map_err(e2s)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(e2s)?;
            Ok(rows)
        })
    }
}

fn row_to_event(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    Ok(EventRecord {
        id: r.get(0)?,
        ts_ms: r.get(1)?,
        kind: r.get(2)?,
        label: r.get(3)?,
        person_id: r.get(4)?,
        cluster_id: r.get(5)?,
        name: r.get(6)?,
        hits: r.get::<_, i64>(7)? as u32,
        snapshot_path: r.get(8)?,
        video_path: r.get(9)?,
        prompt: r.get::<_, i64>(10)? != 0,
        meta_json: r.get(11)?,
    })
}

/// 在给定连接（可为事务）上插入事件，返回新 id 并回填到 `ev.id`。
pub fn insert_event_conn(conn: &Connection, ev: &mut EventRecord) -> Result<i64, String> {
    conn.execute(
        "INSERT INTO events(ts_ms, kind, label, person_id, cluster_id, name, hits, snapshot_path, video_path, prompt, meta_json)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        params![
            ev.ts_ms,
            ev.kind,
            ev.label,
            ev.person_id,
            ev.cluster_id,
            ev.name,
            ev.hits as i64,
            ev.snapshot_path,
            ev.video_path,
            if ev.prompt { 1 } else { 0 },
            ev.meta_json,
        ],
    )
    .map_err(e2s)?;
    let id = conn.last_insert_rowid();
    ev.id = id;
    Ok(id)
}

/// 事件表访问句柄（共享 `Db`）。
#[derive(Clone)]
pub struct EventStore {
    db: Db,
}

impl EventStore {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    pub fn open(path: &Path) -> Result<Self, String> {
        Ok(Self::new(Db::open(path)?))
    }

    pub fn open_in_memory() -> Result<Self, String> {
        Ok(Self::new(Db::open_in_memory()?))
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn insert_event(&self, ev: &mut EventRecord) -> Result<i64, String> {
        self.db.with_tx(|tx| insert_event_conn(tx, ev))
    }

    pub fn get(&self, id: i64) -> Result<Option<EventRecord>, String> {
        self.db.with_conn(|c| {
            c.query_row(
                "SELECT id, ts_ms, kind, label, person_id, cluster_id, name, hits, snapshot_path, video_path, prompt, meta_json FROM events WHERE id=?1",
                params![id],
                row_to_event,
            )
            .optional()
            .map_err(e2s)
        })
    }

    pub fn count(&self) -> Result<usize, String> {
        self.db.with_conn(|c| {
            c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get::<_, i64>(0))
                .map(|n| n as usize)
                .map_err(e2s)
        })
    }

    pub fn schema_version(&self) -> Result<i64, String> {
        self.db.schema_version()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_version_and_event_roundtrip() {
        let store = EventStore::open_in_memory().unwrap();
        assert_eq!(store.schema_version().unwrap(), SCHEMA_VERSION);
        let mut ev = EventRecord::new(1_700_000_000_000, "stranger_enter", "stranger");
        ev.cluster_id = Some(7);
        ev.hits = 2;
        ev.snapshot_path = Some("data/captures/2026-12-26/010101.jpg".into());
        let id = store.insert_event(&mut ev).unwrap();
        assert_eq!(ev.id, id);
        let got = store.get(id).unwrap().unwrap();
        assert_eq!(got.kind, "stranger_enter");
        assert_eq!(got.label, "stranger");
        assert_eq!(got.cluster_id, Some(7));
        assert_eq!(got.hits, 2);
        assert!(!got.prompt);
        assert_eq!(got.meta_json, "{}");
        assert!(store.get(9999).unwrap().is_none());

        let mut newer = EventRecord::new(1_700_000_001_000, "owner_enter", "owner");
        store.insert_event(&mut newer).unwrap();
        let recent = store.list_recent(10).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].kind, "owner_enter");
        assert_eq!(store.count().unwrap(), 2);
    }
}
