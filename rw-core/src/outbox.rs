//! 持久化 outbox：先落盘再投递；指数退避；永久失败终态；容量上限淘汰最旧。
use crate::config::OutboxConfig;
use crate::event::EventRecord;
use crate::store::{insert_event_conn, Db};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const ERR_TRUNCATE: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboxStatus {
    Pending,
    Delivered,
    FailedPermanent,
    Expired,
}

impl OutboxStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            OutboxStatus::Pending => "pending",
            OutboxStatus::Delivered => "delivered",
            OutboxStatus::FailedPermanent => "failed_permanent",
            OutboxStatus::Expired => "expired",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "delivered" => Some(Self::Delivered),
            "failed_permanent" => Some(Self::FailedPermanent),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

/// 渠道发送结果（由 notify 返回，outbox 用它决定 mark_ok / mark_fail）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryResult {
    pub ok: bool,
    pub retryable: bool,
    pub error: String,
}

impl DeliveryResult {
    pub fn success() -> Self {
        Self { ok: true, retryable: false, error: String::new() }
    }
    pub fn retryable(error: impl Into<String>) -> Self {
        Self { ok: false, retryable: true, error: error.into() }
    }
    pub fn permanent(error: impl Into<String>) -> Self {
        Self { ok: false, retryable: false, error: error.into() }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxItem {
    pub id: i64,
    pub event_id: Option<i64>,
    pub channel: String,
    pub payload_json: String,
    pub dedup_key: String,
    pub attempts: u32,
    pub next_attempt_at: i64,
    pub status: OutboxStatus,
    pub last_error: String,
    pub created_ms: i64,
    pub delivered_ms: Option<i64>,
}

impl OutboxItem {
    pub fn payload(&self) -> serde_json::Value {
        serde_json::from_str(&self.payload_json).unwrap_or(serde_json::Value::Null)
    }
}

#[derive(Debug, Clone)]
pub struct OutboxSettings {
    pub initial_backoff_ms: i64,
    pub max_backoff_ms: i64,
    pub max_pending: usize,
}

impl Default for OutboxSettings {
    fn default() -> Self {
        Self { initial_backoff_ms: 5_000, max_backoff_ms: 86_400_000, max_pending: 1000 }
    }
}

impl From<&OutboxConfig> for OutboxSettings {
    fn from(c: &OutboxConfig) -> Self {
        Self {
            initial_backoff_ms: c.initial_backoff_ms.max(1) as i64,
            max_backoff_ms: c.max_backoff_ms.max(1) as i64,
            max_pending: c.max_pending.max(1),
        }
    }
}

/// 指数退避：`attempts_after_failure` 次失败后等待
/// `min(initial * 2^(attempts-1), max)` 毫秒；乘法/移位饱和，不会溢出。
pub fn backoff_ms(attempts_after_failure: u32, initial_ms: i64, max_ms: i64) -> i64 {
    let initial = initial_ms.max(1);
    let max = max_ms.max(initial);
    let shift = attempts_after_failure.saturating_sub(1).min(30);
    let mult = 1i64.checked_shl(shift).unwrap_or(i64::MAX);
    initial.saturating_mul(mult).min(max).max(initial)
}

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn row_to_item(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxItem> {
    let status_str: String = r.get(7)?;
    Ok(OutboxItem {
        id: r.get(0)?,
        event_id: r.get(1)?,
        channel: r.get(2)?,
        payload_json: r.get(3)?,
        dedup_key: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        attempts: r.get::<_, i64>(5)? as u32,
        next_attempt_at: r.get(6)?,
        status: OutboxStatus::parse(&status_str).unwrap_or(OutboxStatus::Pending),
        last_error: r.get(8)?,
        created_ms: r.get(9)?,
        delivered_ms: r.get(10)?,
    })
}

const COLS: &str = "id, event_id, channel, payload_json, dedup_key, attempts, next_attempt_at, status, last_error, created_ms, delivered_ms";

/// 在给定连接（可为事务）上入队。返回 `None` 表示 dedup_key 已存在（幂等）。
pub fn enqueue_conn(
    conn: &Connection,
    channel: &str,
    dedup_key: Option<&str>,
    payload_json: &str,
    now_ms: i64,
    settings: &OutboxSettings,
) -> Result<Option<i64>, String> {
    let key = dedup_key.map(|s| s.trim()).filter(|s| !s.is_empty());
    conn.execute(
        "INSERT OR IGNORE INTO outbox(event_id, channel, payload_json, dedup_key, attempts, next_attempt_at, status, last_error, created_ms)
         VALUES(NULL, ?1, ?2, ?3, 0, ?4, 'pending', '', ?4)",
        params![channel, payload_json, key, now_ms],
    )
    .map_err(e2s)?;
    if conn.changes() == 0 {
        return Ok(None);
    }
    let id = conn.last_insert_rowid();
    // 容量上限：淘汰最旧 pending（标记 expired），保证 pending 数 <= max_pending
    loop {
        let pending: i64 = conn
            .query_row("SELECT COUNT(*) FROM outbox WHERE status='pending'", [], |r| r.get(0))
            .map_err(e2s)?;
        if pending as usize <= settings.max_pending {
            break;
        }
        let oldest: Option<i64> = conn
            .query_row(
                "SELECT id FROM outbox WHERE status='pending' ORDER BY created_ms ASC, id ASC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(e2s)?;
        match oldest {
            Some(old) if old != id => {
                conn.execute(
                    "UPDATE outbox SET status='expired', last_error='capacity limit: evicted oldest pending' WHERE id=?1 AND status='pending'",
                    params![old],
                )
                .map_err(e2s)?;
            }
            _ => break,
        }
    }
    Ok(Some(id))
}

/// Outbox 访问句柄（与 `EventStore` 可共享同一 `Db` → 同事务）。
#[derive(Clone)]
pub struct Outbox {
    db: Db,
    settings: OutboxSettings,
}

impl Outbox {
    pub fn new(db: Db, settings: OutboxSettings) -> Self {
        Self { db, settings }
    }

    pub fn from_config(db: Db, cfg: &OutboxConfig) -> Self {
        Self::new(db, OutboxSettings::from(cfg))
    }

    pub fn open(path: &Path, cfg: &OutboxConfig) -> Result<Self, String> {
        Ok(Self::from_config(Db::open(path)?, cfg))
    }

    pub fn open_with_settings(path: &Path, settings: OutboxSettings) -> Result<Self, String> {
        Ok(Self::new(Db::open(path)?, settings))
    }

    pub fn open_in_memory(cfg: &OutboxConfig) -> Result<Self, String> {
        Ok(Self::from_config(Db::open_in_memory()?, cfg))
    }

    pub fn open_in_memory_with_settings(settings: OutboxSettings) -> Result<Self, String> {
        Ok(Self::new(Db::open_in_memory()?, settings))
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn settings(&self) -> &OutboxSettings {
        &self.settings
    }

    /// 入队一条待投递消息。`dedup_key` 为空/None 表示不去重。
    pub fn enqueue(
        &self,
        channel: &str,
        dedup_key: Option<&str>,
        payload_json: &str,
        now_ms: i64,
    ) -> Result<Option<i64>, String> {
        self.db.with_tx(|tx| {
            enqueue_conn(tx, channel, dedup_key, payload_json, now_ms, &self.settings)
        })
    }

    /// 事件写入 + 入队：**同一事务**，任一步失败整体回滚。
    /// `dedup_key` 已存在时事件仍会写入，outbox 返回 None（幂等）。
    pub fn insert_event_and_enqueue(
        &self,
        ev: &mut EventRecord,
        channel: &str,
        dedup_key: Option<&str>,
        payload_json: &str,
        now_ms: i64,
    ) -> Result<(i64, Option<i64>), String> {
        self.db.with_tx(|tx| {
            let event_id = insert_event_conn(tx, ev)?;
            let outbox_id = enqueue_conn(tx, channel, dedup_key, payload_json, now_ms, &self.settings)?;
            // 回填 outbox.event_id
            if let Some(oid) = outbox_id {
                tx.execute(
                    "UPDATE outbox SET event_id=?1 WHERE id=?2",
                    params![event_id, oid],
                )
                .map_err(e2s)?;
            }
            Ok((event_id, outbox_id))
        })
    }

    /// 到期可投递项：`status='pending' AND next_attempt_at <= now`，按 next_attempt_at 升序。
    pub fn due(&self, now_ms: i64, limit: usize) -> Result<Vec<OutboxItem>, String> {
        self.db.with_conn(|c| {
            let sql = format!(
                "SELECT {COLS} FROM outbox WHERE status='pending' AND next_attempt_at <= ?1 ORDER BY next_attempt_at ASC, id ASC LIMIT ?2"
            );
            let mut stmt = c.prepare(&sql).map_err(e2s)?;
            let rows = stmt
                .query_map(params![now_ms, limit as i64], row_to_item)
                .map_err(e2s)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(e2s)?;
            Ok(rows)
        })
    }

    /// 投递成功 → delivered。
    pub fn mark_ok(&self, id: i64, now_ms: i64) -> Result<(), String> {
        self.db.with_tx(|tx| {
            let n = tx
                .execute(
                    "UPDATE outbox SET status='delivered', delivered_ms=?2, last_error='' WHERE id=?1 AND status='pending'",
                    params![id, now_ms],
                )
                .map_err(e2s)?;
            if n == 0 {
                return Err(format!("outbox item {id} 不存在或不是 pending"));
            }
            Ok(())
        })
    }

    /// 主动跳过未发送的 pending 项：原子标记为 `expired` 终态（不增加 attempts，不改 delivered_ms）。
    /// 非 pending 或不存在时返回 Err。
    pub fn mark_skipped(&self, id: i64, now_ms: i64, reason: &str) -> Result<OutboxStatus, String> {
        self.db.with_tx(|tx| {
            let err_trunc: String = reason.chars().take(ERR_TRUNCATE).collect();
            let n = tx
                .execute(
                    "UPDATE outbox SET status='expired', next_attempt_at=?2, last_error=?3 WHERE id=?1 AND status='pending'",
                    params![id, now_ms, err_trunc],
                )
                .map_err(e2s)?;
            if n == 0 {
                return Err(format!("outbox item {id} 不存在或不是 pending，无法跳过"));
            }
            Ok(OutboxStatus::Expired)
        })
    }

    /// 记录一次失败：
    /// - `permanent=true` 或重试耗尽/不可重试 → `failed_permanent`（终态，不再出现在 due）
    /// - 否则 attempts+1，`next_attempt_at = now + backoff(attempts)`
    pub fn mark_fail(&self, id: i64, permanent: bool, now_ms: i64, error: &str) -> Result<OutboxStatus, String> {
        self.db.with_tx(|tx| {
            let attempts: Option<i64> = tx
                .query_row("SELECT attempts FROM outbox WHERE id=?1", params![id], |r| r.get(0))
                .optional()
                .map_err(e2s)?;
            let attempts = match attempts {
                Some(a) => a,
                None => return Err(format!("outbox item {id} 不存在")),
            };
            let redacted_err = crate::redact::redact_text_urls(error);
            let err_trunc: String = redacted_err.chars().take(ERR_TRUNCATE).collect();
            let err_trunc = crate::redact::redact_text_urls(&err_trunc);
            let next_attempts = attempts + 1;
            if permanent {
                tx.execute(
                    "UPDATE outbox SET status='failed_permanent', attempts=?2, last_error=?3 WHERE id=?1",
                    params![id, next_attempts, err_trunc],
                )
                .map_err(e2s)?;
                return Ok(OutboxStatus::FailedPermanent);
            }
            let delay = backoff_ms(next_attempts as u32, self.settings.initial_backoff_ms, self.settings.max_backoff_ms);
            tx.execute(
                "UPDATE outbox SET status='pending', attempts=?2, next_attempt_at=?3, last_error=?4 WHERE id=?1",
                params![id, next_attempts, now_ms.saturating_add(delay), err_trunc],
            )
            .map_err(e2s)?;
            Ok(OutboxStatus::Pending)
        })
    }

    /// 把一次渠道发送结果写入 outbox。
    pub fn mark_result(&self, id: i64, res: &DeliveryResult, now_ms: i64) -> Result<OutboxStatus, String> {
        if res.ok {
            self.mark_ok(id, now_ms)?;
            Ok(OutboxStatus::Delivered)
        } else {
            self.mark_fail(id, !res.retryable, now_ms, &res.error)
        }
    }

    /// 待投递（pending）条数。
    pub fn len_pending(&self) -> Result<usize, String> {
        self.count_status(OutboxStatus::Pending)
    }

    pub fn count_status(&self, status: OutboxStatus) -> Result<usize, String> {
        self.db.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM outbox WHERE status=?1",
                params![status.as_str()],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
            .map_err(e2s)
        })
    }

    pub fn list_all(&self, limit: usize) -> Result<Vec<OutboxItem>, String> {
        self.db.with_conn(|c| {
            let sql = format!("SELECT {COLS} FROM outbox ORDER BY id ASC LIMIT ?1");
            let mut stmt = c.prepare(&sql).map_err(e2s)?;
            let rows = stmt
                .query_map(params![limit as i64], row_to_item)
                .map_err(e2s)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(e2s)?;
            Ok(rows)
        })
    }

    pub fn get(&self, id: i64) -> Result<Option<OutboxItem>, String> {
        self.db.with_conn(|c| {
            let sql = format!("SELECT {COLS} FROM outbox WHERE id=?1");
            c.query_row(&sql, params![id], row_to_item).optional().map_err(e2s)
        })
    }

    pub fn schema_version(&self) -> Result<i64, String> {
        self.db.schema_version()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::OutboxConfig;
    use crate::store::EventStore;

    fn settings(max_pending: usize) -> OutboxSettings {
        OutboxSettings { initial_backoff_ms: 1_000, max_backoff_ms: 8_000, max_pending }
    }

    #[test]
    fn backoff_is_exponential_and_capped() {
        assert_eq!(backoff_ms(1, 5_000, 60_000), 5_000);
        assert_eq!(backoff_ms(2, 5_000, 60_000), 10_000);
        assert_eq!(backoff_ms(3, 5_000, 60_000), 20_000);
        assert_eq!(backoff_ms(4, 5_000, 60_000), 40_000);
        assert_eq!(backoff_ms(5, 5_000, 60_000), 60_000, "封顶");
        assert_eq!(backoff_ms(100, 5_000, 60_000), 60_000, "大 attempts 不溢出");
    }

    #[test]
    fn event_and_enqueue_share_one_transaction() {
        let outbox = Outbox::open_in_memory_with_settings(settings(10)).unwrap();
        let store = EventStore::new(outbox.db().clone());
        // 用触发器模拟入队失败：事件必须一起回滚
        outbox
            .db()
            .with_conn(|c| {
                c.execute_batch(
                    "CREATE TRIGGER fail_boom BEFORE INSERT ON outbox WHEN NEW.channel='boom' BEGIN SELECT RAISE(ABORT, 'boom'); END;",
                )
                .map_err(|e| e.to_string())
            })
            .unwrap();
        let mut ev = EventRecord::new(1_000, "stranger_enter", "stranger");
        let err = outbox
            .insert_event_and_enqueue(&mut ev, "boom", Some("k-fail"), "{\"text\":\"x\"}", 1_000)
            .unwrap_err();
        assert!(err.contains("boom"), "{err}");
        assert_eq!(store.count().unwrap(), 0, "入队失败时事件必须回滚");
        assert_eq!(outbox.len_pending().unwrap(), 0);

        // 成功路径：事件 + outbox 同时存在且互相引用
        let mut ok = EventRecord::new(2_000, "owner_enter", "owner");
        let (eid, oid) = outbox
            .insert_event_and_enqueue(&mut ok, "wecom_bot", Some("k-ok"), "{\"text\":\"hello\"}", 2_000)
            .unwrap();
        let oid = oid.unwrap();
        assert_eq!(store.count().unwrap(), 1);
        let got_ev = store.get(eid).unwrap().unwrap();
        assert_eq!(got_ev.kind, "owner_enter");
        let item = outbox.get(oid).unwrap().unwrap();
        assert_eq!(item.event_id, Some(eid));
        assert_eq!(item.status, OutboxStatus::Pending);
        assert_eq!(item.dedup_key, "k-ok");
        assert_eq!(item.payload()["text"], "hello");
    }

    #[test]
    fn failures_back_off_then_due_and_deadletter_on_permanent() {
        let ob = Outbox::open_in_memory_with_settings(settings(10)).unwrap();
        let id = ob.enqueue("wecom_bot", None, "{\"text\":\"a\"}", 10_000).unwrap().unwrap();
        // 首次 due
        let due = ob.due(10_000, 10).unwrap();
        assert_eq!(due.len(), 1);
        // 第 1 次失败 → 等 1s
        let st = ob.mark_fail(id, false, 10_000, "HTTP 503").unwrap();
        assert_eq!(st, OutboxStatus::Pending);
        assert!(ob.due(10_999, 10).unwrap().is_empty(), "未到退避时间");
        assert_eq!(ob.due(11_000, 10).unwrap().len(), 1);
        // 第 2 次失败 → 等 2s
        assert_eq!(ob.mark_fail(id, false, 11_000, "timeout").unwrap(), OutboxStatus::Pending);
        assert!(ob.due(12_999, 10).unwrap().is_empty());
        assert_eq!(ob.due(13_000, 10).unwrap().len(), 1);
        // 第 3 次失败 → 等 4s
        ob.mark_fail(id, false, 13_000, "timeout").unwrap();
        assert!(ob.due(16_999, 10).unwrap().is_empty());
        let item = ob.get(id).unwrap().unwrap();
        assert_eq!(item.attempts, 3);
        assert_eq!(item.last_error, "timeout");
        // 永久失败（4xx 非重试）→ 终态，不再 due
        let st = ob.mark_fail(id, true, 17_000, "HTTP 400").unwrap();
        assert_eq!(st, OutboxStatus::FailedPermanent);
        assert!(ob.due(999_999_999, 10).unwrap().is_empty(), "永久失败不再重试");
        assert_eq!(ob.len_pending().unwrap(), 0);
        assert_eq!(ob.count_status(OutboxStatus::FailedPermanent).unwrap(), 1);

        // 成功路径
        let id2 = ob.enqueue("wecom_bot", None, "{\"text\":\"b\"}", 20_000).unwrap().unwrap();
        ob.mark_ok(id2, 20_500).unwrap();
        let item2 = ob.get(id2).unwrap().unwrap();
        assert_eq!(item2.status, OutboxStatus::Delivered);
        assert_eq!(item2.delivered_ms, Some(20_500));
        assert!(ob.due(100_000, 10).unwrap().is_empty());
    }

    #[test]
    fn t3s_mark_fail_redacts_secrets_in_db_last_error() {
        let dir = std::env::temp_dir().join(format!("rw_t3s_outbox_{}_{}", std::process::id(), crate::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("outbox.db");
        let ob = Outbox::open(&db_path, &OutboxConfig::default()).unwrap();
        let id = ob.enqueue("webhook", None, "{}", 1_000).unwrap().unwrap();
        let err = "error sending request for url (https://hook.example.com/cb?token=supersecret) rtsp://u:DbPass99@h/x";
        ob.mark_fail(id, false, 2_000, err).unwrap();
        drop(ob);
        let reopened = Outbox::open(&db_path, &OutboxConfig::default()).unwrap();
        let item = reopened.get(id).unwrap().unwrap();
        let raw_db: String = reopened.db().with_conn(|c| {
            c.query_row("SELECT last_error FROM outbox WHERE id=?1", rusqlite::params![id], |r| r.get(0)).map_err(|e| e.to_string())
        }).unwrap();
        assert!(!item.last_error.contains("supersecret") && !item.last_error.contains("DbPass99"), "{}", item.last_error);
        assert!(!raw_db.contains("supersecret") && !raw_db.contains("DbPass99"), "{raw_db}");
        assert!(raw_db.contains("token=***") && raw_db.contains("u:***@"), "{raw_db}");
        drop(reopened);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn capacity_limit_evicts_oldest_pending() {
        let s = settings(2);
        let ob = Outbox::open_in_memory_with_settings(s).unwrap();
        let a = ob.enqueue("wecom_bot", None, "{\"n\":1}", 1).unwrap().unwrap();
        let b = ob.enqueue("wecom_bot", None, "{\"n\":2}", 2).unwrap().unwrap();
        let c = ob.enqueue("wecom_bot", None, "{\"n\":3}", 3).unwrap().unwrap();
        assert_eq!(ob.len_pending().unwrap(), 2);
        assert_eq!(ob.get(a).unwrap().unwrap().status, OutboxStatus::Expired, "最旧被淘汰");
        assert_eq!(ob.get(b).unwrap().unwrap().status, OutboxStatus::Pending);
        assert_eq!(ob.get(c).unwrap().unwrap().status, OutboxStatus::Pending);
        let due = ob.due(100, 10).unwrap();
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].id, b);
        assert_eq!(due[1].id, c);
    }

    #[test]
    fn dedup_key_is_idempotent_and_due_orders_ascending() {
        let ob = Outbox::open_in_memory(&OutboxConfig::default()).unwrap();
        let first = ob.enqueue("wecom_bot", Some("enter:stranger:100"), "{}", 100).unwrap();
        let dup = ob.enqueue("wecom_bot", Some("enter:stranger:100"), "{}", 101).unwrap();
        assert!(first.is_some());
        assert!(dup.is_none(), "同 dedup_key 不重复入队");
        assert_eq!(ob.len_pending().unwrap(), 1);

        // 不同 next_attempt_at 的排序：手工制造早/晚到期项
        let x = ob.enqueue("wecom_bot", None, "{\"x\":1}", 500).unwrap().unwrap();
        let y = ob.enqueue("wecom_bot", None, "{\"y\":1}", 300).unwrap().unwrap();
        let due = ob.due(500, 10).unwrap();
        // 先入队的 first(100) 再 y(300) 再 x(500)? 按 next_attempt_at 排序
        assert_eq!(due.iter().map(|i| i.next_attempt_at).collect::<Vec<_>>(), vec![100, 300, 500]);
        assert_eq!(due.last().unwrap().id, x);
        assert_eq!(due[1].id, y);
        assert_eq!(ob.due(500, 2).unwrap().len(), 2, "limit 生效");
    }

    #[test]
    fn mark_skipped_expires_only_pending_without_attempts_change() {
        let ob = Outbox::open_in_memory_with_settings(settings(10)).unwrap();
        let id = ob.enqueue("wecom_bot", None, "{\"a\":1}", 1_000).unwrap().unwrap();
        let st = ob.mark_skipped(id, 2_000, "channel disabled or events=false: skip").unwrap();
        assert_eq!(st, OutboxStatus::Expired);
        let item = ob.get(id).unwrap().unwrap();
        assert_eq!(item.status, OutboxStatus::Expired);
        assert_eq!(item.attempts, 0, "跳过未发送不增加 attempts");
        assert_eq!(item.next_attempt_at, 2_000);
        assert!(item.last_error.contains("events=false"));
        assert!(ob.due(999_999, 10).unwrap().is_empty());
        assert!(ob.mark_skipped(id, 3_000, "again").is_err(), "非 pending 返回 Err");
        assert!(!ob.get(id).unwrap().unwrap().last_error.contains("again"));

        let id2 = ob.enqueue("wecom_bot", None, "{\"a\":2}", 4_000).unwrap().unwrap();
        ob.mark_ok(id2, 4_500).unwrap();
        assert!(ob.mark_skipped(id2, 5_000, "nope").is_err());
        assert_eq!(ob.get(id2).unwrap().unwrap().status, OutboxStatus::Delivered, "不覆盖 delivered");
        assert!(ob.mark_skipped(999_999, 5_000, "missing").is_err());
    }
}
