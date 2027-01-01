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
/// 未识别的 kindCategory 显式返回空集（`1=0`），不再静默忽略。
pub fn build_event_where(filter: &EventFilter) -> (String, Vec<SqlValue>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();
    if let Some(cat) = filter.kind_category.as_deref().map(str::trim) {
        match cat {
            "" | "all" => {}
            "owner" => clauses.push("(substr(kind,1,6) = 'owner_' OR kind = 'owner')".into()),
            "family" => clauses.push("kind = 'family_enter'".into()),
            "guest" => clauses.push("kind = 'guest_enter'".into()),
            "known" => clauses.push("substr(kind,1,6) = 'known_'".into()),
            "blocked" => clauses.push("substr(kind,1,8) = 'blocked_'".into()),
            "ignored" => clauses.push("kind = 'ignored_enter'".into()),
            "stranger" => clauses.push("substr(kind,1,9) = 'stranger_'".into()),
            _ => clauses.push("1=0".into()),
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
        let mut parts = vec!["instr(lower(COALESCE(name,'') || ' ' || COALESCE(label,'')), lower(?)) > 0".to_string()];
        params.push(SqlValue::Text(q.to_string()));
        for term in search_terms_to_kinds(q) {
            if let Some(prefix) = term.strip_suffix('*') {
                parts.push("kind LIKE ?".into());
                params.push(SqlValue::Text(format!("{prefix}%")));
            } else {
                parts.push("kind = ?".into());
                params.push(SqlValue::Text(term));
            }
        }
        clauses.push(format!("({})", parts.join(" OR ")));
    }
    if clauses.is_empty() { (String::new(), params) } else { (format!("WHERE {}", clauses.join(" AND ")), params) }
}

/// 把搜索词里的 UI 中文类别文案（已拉黑/已忽略/陌生人进入/本人/家人/访客/熟人）与英文
/// 类别词映射为 kind 匹配集合；带 `*` 后缀表示前缀匹配（如 `blocked_*`），否则为完整 kind。
/// 普通名字（如「小李」）不映射，仍走 name/label 的 instr 搜索。
pub fn search_terms_to_kinds(text: &str) -> Vec<String> {
    let t = text.trim().to_lowercase();
    if t.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    fn push(out: &mut Vec<String>, v: &str) {
        if !out.iter().any(|x| x == v) {
            out.push(v.to_string());
        }
    }
    if t.contains("已拉黑") || t.contains("拉黑") {
        push(&mut out, "blocked_*");
    }
    if t.contains("已忽略") || t.contains("忽略") {
        push(&mut out, "ignored_enter");
    }
    if t.contains("陌生人进入") || t.contains("陌生人") {
        push(&mut out, "stranger_*");
    }
    if t.contains("本人") {
        push(&mut out, "owner");
        push(&mut out, "owner_*");
    }
    if t.contains("家人") {
        push(&mut out, "family_enter");
    }
    if t.contains("访客") {
        push(&mut out, "guest_enter");
    }
    if t.contains("熟人") {
        push(&mut out, "known_*");
    }
    match t.as_str() {
        "owner" => { push(&mut out, "owner"); push(&mut out, "owner_*"); }
        "stranger" => push(&mut out, "stranger_*"),
        "blocked" => push(&mut out, "blocked_*"),
        "ignored" => push(&mut out, "ignored_enter"),
        "family" => push(&mut out, "family_enter"),
        "guest" => push(&mut out, "guest_enter"),
        "known" => push(&mut out, "known_*"),
        _ => {}
    }
    out
}

/// 按精确 id 查看单个事件（相册/通知点入直达详情，不依赖筛选巧合）。
pub fn event_by_id_impl(state: &AppState, id: i64) -> Result<Option<EventRow>, String> {
    if id <= 0 {
        return Ok(None);
    }
    let Some(conn) = open_events_ro(&state.outbox_db())? else {
        return Ok(None);
    };
    let sql = "SELECT id, ts_ms, kind, label, name, hits, prompt, snapshot_path, video_path FROM events WHERE id = ?";
    let mut stmt = conn.prepare(sql).map_err(|e| format!("查询事件失败：{e}"))?;
    let rows = stmt.query_map([id], |r| {
        Ok((
            r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?,
            r.get::<_, Option<String>>(7)?, r.get::<_, Option<String>>(8)?,
        ))
    }).map_err(|e| format!("查询事件失败：{e}"))?;
    for row in rows {
        let (id, ts_ms, kind, label, name, hits, prompt, snap, vid) = row.map_err(|e| format!("读取事件失败：{e}"))?;
        let (video_path, video_pending) = match vid.as_deref() {
            Some(v) => video_media_state(state, v),
            None => (None, false),
        };
        return Ok(Some(EventRow {
            id, ts_ms, kind, label, name,
            hits: hits.max(0) as u32, prompt: prompt != 0,
            snapshot_path: snap.as_deref().and_then(|s| state.safe_media(s)),
            video_path, video_pending,
        }));
    }
    Ok(None)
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
    let Some(conn) = open_events_ro(&state.outbox_db())? else { return Ok(Vec::new()) };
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
    let Some(conn) = open_events_ro(&state.outbox_db())? else { return Ok(Vec::new()) };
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
    let scanned = retention::scan_regular_files(&state.captures_dir());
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
    let events = retention::load_events_readonly(&state.outbox_db())?;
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



#[cfg(test)]
mod t4_tests {
    use super::*;

    #[test]
    fn t4_event_filter_family_guest_blocked_ignored_exact_and_exclusive() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE events(id INTEGER PRIMARY KEY, kind TEXT, label TEXT, name TEXT, ts_ms INTEGER);
             INSERT INTO events(id,kind,label,name,ts_ms) VALUES
             (1,'owner_enter','owner',NULL,1),
             (2,'owner_extra','owner',NULL,2),
             (3,'known_enter','known','熟人',3),
             (4,'known_custom','known','熟人2',4),
             (5,'family_enter','family','家人甲',5),
             (6,'guest_enter','guest','访客乙',6),
             (7,'blocked_enter','blocked',NULL,7),
             (8,'ignored_enter','ignored',NULL,8),
             (9,'stranger_enter','stranger',NULL,9),
             (10,'stranger_mark_prompt','stranger',NULL,10);",
        ).unwrap();
        let query_ids = |cat: &str| -> Vec<i64> {
            let f = EventFilter { kind_category: Some(cat.to_string()), ..Default::default() };
            let (w, p) = build_event_where(&f);
            let mut stmt = conn.prepare(&format!("SELECT id FROM events {w} ORDER BY id")).unwrap();
            stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| r.get::<_, i64>(0))
                .unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(query_ids("family"), vec![5], "family 只命中 family_enter");
        assert_eq!(query_ids("guest"), vec![6], "guest 只命中 guest_enter");
        assert_eq!(query_ids("blocked"), vec![7], "blocked 前缀");
        assert_eq!(query_ids("ignored"), vec![8], "ignored_enter");
        assert_eq!(query_ids("owner"), vec![1, 2]);
        assert_eq!(query_ids("known"), vec![3, 4], "known 仅 legacy known_，不混 family/guest");
        assert_eq!(query_ids("stranger"), vec![9, 10], "stranger 含 prompt");
    }

    fn t9_temp_root(tag: &str) -> PathBuf {
        let d = PathBuf::from("D:/Rust/tmp").join(format!("t9_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn t9_search_terms_to_kinds_maps_chinese_and_english() {
        assert_eq!(search_terms_to_kinds("已拉黑"), vec!["blocked_*"]);
        assert_eq!(search_terms_to_kinds("拉黑"), vec!["blocked_*"]);
        assert_eq!(search_terms_to_kinds("陌生人进入"), vec!["stranger_*"]);
        assert_eq!(search_terms_to_kinds("陌生人"), vec!["stranger_*"]);
        assert_eq!(search_terms_to_kinds("已忽略"), vec!["ignored_enter"]);
        assert_eq!(search_terms_to_kinds("家人"), vec!["family_enter"]);
        assert_eq!(search_terms_to_kinds("访客"), vec!["guest_enter"]);
        assert_eq!(search_terms_to_kinds("本人"), vec!["owner", "owner_*"]);
        assert_eq!(search_terms_to_kinds("熟人"), vec!["known_*"]);
        assert_eq!(search_terms_to_kinds("stranger"), vec!["stranger_*"]);
        assert_eq!(search_terms_to_kinds("ignored"), vec!["ignored_enter"]);
        assert_eq!(search_terms_to_kinds("小李"), Vec::<String>::new(), "普通名字不映射 kind");
        assert_eq!(search_terms_to_kinds("已拉黑 小李"), vec!["blocked_*"], "混合：命中类别词");
        assert_eq!(search_terms_to_kinds(""), Vec::<String>::new());
    }

    #[test]
    fn t9_chinese_query_hits_kind_rows_and_keeps_name_search() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE events(id INTEGER PRIMARY KEY, kind TEXT, label TEXT, name TEXT, ts_ms INTEGER);
             INSERT INTO events(id,kind,label,name,ts_ms) VALUES
             (1,'blocked_enter','blocked',NULL,1),
             (2,'stranger_enter','stranger',NULL,2),
             (3,'ignored_enter','ignored',NULL,3),
             (4,'owner_enter','owner',NULL,4),
             (5,'stranger_mark_prompt','stranger',NULL,5);",
        ).unwrap();
        let query_ids = |q: &str| -> Vec<i64> {
            let f = EventFilter { query: Some(q.to_string()), ..Default::default() };
            let (w, p) = build_event_where(&f);
            let mut stmt = conn.prepare(&format!("SELECT id FROM events {w} ORDER BY id")).unwrap();
            stmt.query_map(rusqlite::params_from_iter(p.iter()), |r| r.get::<_, i64>(0))
                .unwrap().map(|r| r.unwrap()).collect()
        };
        assert_eq!(query_ids("已拉黑"), vec![1], "中文『已拉黑』命中 blocked_*");
        assert_eq!(query_ids("陌生人进入"), vec![2, 5], "中文『陌生人进入』命中 stranger_* 含 prompt");
        assert_eq!(query_ids("已忽略"), vec![3], "中文『已忽略』命中 ignored_enter");
        assert_eq!(query_ids("owner"), vec![4], "英文 label 搜索保持原行为（instr 命中 label）");
    }

    #[test]
    fn t9_unknown_kind_category_yields_empty_result_not_silent_all() {
        let f = EventFilter { kind_category: Some("nope".into()), ..Default::default() };
        let (w, _p) = build_event_where(&f);
        assert!(w.contains("1=0"), "未识别 kindCategory 应显式返回空集，实际：{w}");
        let f2 = EventFilter { kind_category: Some("  ".into()), ..Default::default() };
        let (w2, _p2) = build_event_where(&f2);
        assert!(!w2.contains("1=0"), "空白 kindCategory 视为未筛选");
    }

    #[test]
    fn t9_event_by_id_exact_match_and_miss() {
        let root = t9_temp_root("evbyid");
        let st = crate::AppState::new(root.clone());
        let db = root.join("var").join("db");
        std::fs::create_dir_all(&db).unwrap();
        let conn = Connection::open(db.join("outbox.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, ts_ms INTEGER NOT NULL, \
             kind TEXT NOT NULL, label TEXT NOT NULL DEFAULT '', person_id INTEGER, cluster_id INTEGER, \
             name TEXT, hits INTEGER NOT NULL DEFAULT 0, snapshot_path TEXT, video_path TEXT, \
             prompt INTEGER NOT NULL DEFAULT 0, meta_json TEXT NOT NULL DEFAULT '{}');",
        ).unwrap();
        conn.execute_batch(
            "INSERT INTO events(id, ts_ms, kind, label, name, hits, snapshot_path) VALUES \
             (7, 111, 'stranger_enter', 'stranger', NULL, 2, NULL), \
             (9, 222, 'owner_enter', 'owner', '主人', 1, NULL);",
        ).unwrap();
        drop(conn);
        let hit = event_by_id_impl(&st, 9).unwrap().expect("应按精确 id 命中");
        assert_eq!(hit.id, 9);
        assert_eq!(hit.kind, "owner_enter");
        assert_eq!(hit.name.as_deref(), Some("主人"));
        assert!(event_by_id_impl(&st, 8).unwrap().is_none(), "不存在 id 返回 None");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
