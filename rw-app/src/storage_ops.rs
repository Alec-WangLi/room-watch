//! B3a 存储清理、统计与事件筛选 IPC 的可测实现（Tauri 命令薄封装在 main.rs）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use rw_core::load_config_with_root;
use rw_core::retention::{
    self, CleanupRecord, CleanupRunDto, DeletePreviewDto, DeleteSummaryDto, RetentionPolicy,
};
use crate::{video_media_state, AppState, EventRow};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct EventFilter {
    pub kind_category: Option<String>,
    pub from_ts_ms: Option<i64>,
    pub to_ts_ms: Option<i64>,
    pub query: Option<String>,
}

/// 构造共享 SQL WHERE（含前导 `WHERE`；无条件时为空字符串），全部值参数绑定。
/// 未识别的 kindCategory 忽略不加条件。
pub fn build_event_where(filter: &EventFilter) -> (String, Vec<SqlValue>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(cat) = filter.kind_category.as_deref().map(str::trim) {
        match cat {
            "owner" => clauses.push("(substr(kind,1,6) = 'owner_' OR kind = 'owner')".into()),
            "known" => clauses.push("substr(kind,1,6) = 'known_'".into()),
            "stranger" => clauses.push("substr(kind,1,9) = 'stranger_'".into()),
            _ => {}
        }
    }
    if let Some(from) = filter.from_ts_ms {
        clauses.push("ts_ms >= ?".into());
        params.push(SqlValue::Integer(from));
    }
    if let Some(to) = filter.to_ts_ms {
        clauses.push("ts_ms < ?".into());
        params.push(SqlValue::Integer(to));
    }
    if let Some(q) = filter.query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        clauses.push("instr(lower(COALESCE(name,'') || ' ' || COALESCE(label,'')), lower(?)) > 0".into());
        params.push(SqlValue::Text(q.to_string()));
    }
    if clauses.is_empty() { (String::new(), params) } else { (format!("WHERE {}", clauses.join(" AND ")), params) }
}

fn open_events_ro(db: &std::path::Path) -> Result<Option<Connection>, String> {
    if !db.exists() { return Ok(None); }
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("打开事件库失败：{e}"))?;
    let _ = conn.busy_timeout(Duration::from_millis(2000));
    let has: i64 = conn.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='events'", [], |r| r.get(0))
        .map_err(|e| format!("检查事件表失败：{e}"))?;
    if has == 0 { return Ok(None); }
    Ok(Some(conn))
}

pub fn list_events_filtered_impl(
    state: &AppState, limit: u32, offset: u32, filter: Option<EventFilter>,
) -> Result<Vec<EventRow>, String> {
    let Some(conn) = open_events_ro(&state.paths.outbox_db())? else { return Ok(Vec::new()) };
    let (where_sql, mut params) = build_event_where(&filter.unwrap_or_default());
    let lim = if limit == 0 { 50 } else { limit.min(1000) } as i64;
    params.push(SqlValue::Integer(lim));
    params.push(SqlValue::Integer(offset as i64));
    let sql = format!(
        "SELECT id, ts_ms, kind, label, name, hits, prompt, snapshot_path, video_path FROM events {where_sql} ORDER BY ts_ms DESC, id DESC LIMIT ? OFFSET ?"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| format!("查询事件失败：{e}"))?;
    let rows = stmt.query_map(params_from_iter(params.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?,
            r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?,
        ))
    }).map_err(|e| format!("查询事件失败：{e}"))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, ts_ms, kind, label, name, hits, prompt, snap, vid) = row.map_err(|e| format!("读取事件失败：{e}"))?;
        let (video_path, video_pending) = match vid.as_deref() {
            Some(v) => video_media_state(state, v),
            None => (None, false),
        };
        out.push(EventRow {
            id, ts_ms, kind, label, name,
            hits: hits.max(0) as u32, prompt: prompt != 0,
            snapshot_path: snap.as_deref().and_then(|s| state.safe_media(s)),
            video_path, video_pending,
        });
    }
    Ok(out)
}

pub fn list_event_ids_impl(state: &AppState, filter: Option<EventFilter>, limit: Option<u32>) -> Result<Vec<i64>, String> {
    let Some(conn) = open_events_ro(&state.paths.outbox_db())? else { return Ok(Vec::new()) };
    let (where_sql, mut params) = build_event_where(&filter.unwrap_or_default());
    let lim = limit.unwrap_or(20_000).clamp(1, 50_000) as i64;
    params.push(SqlValue::Integer(lim));
    let sql = format!("SELECT id FROM events {where_sql} ORDER BY ts_ms DESC, id DESC LIMIT ?");
    let mut stmt = conn.prepare(&sql).map_err(|e| format!("查询事件 ID 失败：{e}"))?;
    let rows = stmt.query_map(params_from_iter(params.iter()), |r| r.get::<_, i64>(0))
        .map_err(|e| format!("查询事件 ID 失败：{e}"))?;
    let mut out = Vec::new();
    for r in rows { out.push(r.map_err(|e| format!("读取事件 ID 失败：{e}"))?); }
    Ok(out)
}

pub fn preview_delete_events_impl(state: &AppState, event_ids: Vec<i64>) -> Result<DeletePreviewDto, String> {
    retention::preview_manual(&state.root, &event_ids, crate::now_ms())
}

pub fn delete_events_with(
    state: &AppState, event_ids: &[i64], delete_photos: bool, delete_videos: bool, now_ms: i64,
    disposer: &dyn Fn(&[PathBuf]) -> Vec<bool>,
) -> Result<DeleteSummaryDto, String> {
    if event_ids.len() > 50_000 { return Err("单次删除事件数不能超过 50000".into()); }
    let _lock = retention::CleanupLock::acquire(&state.root, now_ms)?
        .ok_or_else(|| retention::LOCK_BUSY_REASON.to_string())?;
    retention::execute_manual(&state.root, event_ids, delete_photos, delete_videos, now_ms, disposer, &|| false)
}

pub fn delete_events_impl(
    state: &AppState, event_ids: Vec<i64>, delete_photos: bool, delete_videos: bool,
) -> Result<DeleteSummaryDto, String> {
    delete_events_with(state, &event_ids, delete_photos, delete_videos, crate::now_ms(), &|batch: &[PathBuf]| retention::recycle_paths(batch))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct StorageStatsDto {
    pub total_bytes: u64,
    pub jpg_bytes: u64,
    pub mp4_bytes: u64,
    pub jpg_count: u64,
    pub mp4_count: u64,
    pub orphan_jpg_count: u64,
    pub orphan_jpg_bytes: u64,
    pub event_count: u64,
    pub max_total_gb: f64,
    pub keep_days: u32,
    pub min_free_gb: f64,
    pub auto_clean: bool,
    pub check_minutes: u64,
    pub last_cleanup: Option<CleanupRecord>,
}

fn ext_lower(p: &std::path::Path) -> String {
    p.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default()
}

pub fn get_storage_stats_impl(state: &AppState) -> Result<StorageStatsDto, String> {
    let cfg = load_config_with_root(&state.config_path, Some(&state.root))?;
    let policy = RetentionPolicy::from_app_config(&cfg);
    let scanned = retention::scan_regular_files(&state.paths.captures_dir());
    let mut total_bytes = 0u64;
    let (mut jpg_bytes, mut jpg_count, mut mp4_bytes, mut mp4_count) = (0u64, 0u64, 0u64, 0u64);
    for f in &scanned {
        total_bytes = total_bytes.saturating_add(f.size);
        match ext_lower(&f.path).as_str() {
            "jpg" => { jpg_count += 1; jpg_bytes = jpg_bytes.saturating_add(f.size); }
            "mp4" => { mp4_count += 1; mp4_bytes = mp4_bytes.saturating_add(f.size); }
            _ => {}
        }
    }
    let events = retention::load_events_readonly(&state.paths.outbox_db())?;
    let snap_keys: HashSet<String> = events.iter()
        .filter_map(|e| e.snapshot_path.as_deref())
        .filter_map(|s| retention::resolve_abs_under_root(&state.root, s))
        .map(|p| retention::normalize_pb(&p)).collect();
    // 统计只读：vision.db 打不开时降级（删除路径绝不降级）
    let refs = retention::load_identity_ref_paths(&state.root, &state.paths.vision_db()).unwrap_or_default();
    let mut orphan_jpg_count = 0u64;
    let mut orphan_jpg_bytes = 0u64;
    for f in &scanned {
        if ext_lower(&f.path) != "jpg" { continue; }
        let k = retention::resolve_abs_under_root(&state.root, &f.path.to_string_lossy())
            .map(|p| retention::normalize_pb(&p)).unwrap_or_else(|| retention::normalize_pb(&f.path));
        if !snap_keys.contains(&k) && !refs.contains(&k) {
            orphan_jpg_count += 1;
            orphan_jpg_bytes = orphan_jpg_bytes.saturating_add(f.size);
        }
    }
    Ok(StorageStatsDto {
        total_bytes, jpg_bytes, mp4_bytes, jpg_count, mp4_count,
        orphan_jpg_count, orphan_jpg_bytes,
        event_count: events.len() as u64,
        max_total_gb: policy.max_total_gb, keep_days: policy.keep_days,
        min_free_gb: policy.min_free_gb, auto_clean: policy.auto_clean, check_minutes: policy.check_minutes,
        last_cleanup: retention::read_last_cleanup(&state.root),
    })
}

pub fn run_auto_cleanup_now_impl(state: &AppState) -> Result<CleanupRunDto, String> {
    let cfg = load_config_with_root(&state.config_path, Some(&state.root))?;
    let policy = RetentionPolicy::from_app_config(&cfg);
    retention::run_auto_cleanup(&state.root, &policy, "manual_rules", crate::now_ms(), &retention::permanent_delete, &|| false)
}

