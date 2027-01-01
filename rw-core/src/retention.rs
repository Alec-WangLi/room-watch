//! 共享存储清理内核：路径白名单、身份引用保护、手动/自动清理计划与执行、Windows 回收站。
//!
//! 手动删除（rw-app 回收站闭包）与自动清理（永久删除闭包）共用同一套：
//! 路径白名单、identity 引用保护、共享媒体引用保护、outbox 联动 SQL 与事务（先 commit 后处置文件）。

use crate::config::AppConfig;
use crate::paths::DataPaths;
use rusqlite::{params_from_iter, Connection, OpenFlags, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const LOCK_BUSY_REASON: &str = "已有清理任务正在执行，请稍后再试";
const RECORDING_ACTIVE_MS: i64 = 60_000;
const SQL_BATCH: usize = 400;
const DISPOSE_BATCH: usize = 100;

fn e2s<E: std::fmt::Display>(e: E) -> String { e.to_string() }

#[derive(Debug, Clone, PartialEq)]
pub struct RetentionPolicy {
    pub auto_clean: bool,
    pub keep_days: u32,
    pub max_total_gb: f64,
    pub min_free_gb: f64,
    pub check_minutes: u64,
    pub protect_seconds: u64,
}
impl Default for RetentionPolicy {
    fn default() -> Self {
        Self { auto_clean: true, keep_days: 30, max_total_gb: 20.0, min_free_gb: 3.0, check_minutes: 10, protect_seconds: 300 }
    }
}
impl RetentionPolicy {
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        let s = &cfg.storage;
        let keep_days = cfg.snapshot.as_ref()
            .and_then(|v| v.get("keep_days"))
            .and_then(|v| v.as_u64())
            .unwrap_or(30)
            .clamp(1, 365) as u32;
        let max_total_gb = if s.max_total_gb.is_finite() && s.max_total_gb > 0.0 { s.max_total_gb } else { 20.0 };
        let min_free_gb = if s.min_free_gb.is_finite() && s.min_free_gb >= 0.0 { s.min_free_gb } else { 3.0 };
        Self {
            auto_clean: s.auto_clean,
            keep_days,
            max_total_gb,
            min_free_gb,
            check_minutes: s.check_minutes.clamp(1, 1440),
            protect_seconds: s.protect_seconds.max(60),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CleanupRecord {
    pub last_run_ms: i64,
    pub trigger: String,
    pub removed_events: u64,
    pub removed_files: u64,
    pub freed_bytes: u64,
    pub kept_referenced_files: u64,
    pub failed_files: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct CleanupRunDto {
    pub ran: bool,
    pub skipped_reason: String,
    pub removed_events: u64,
    pub removed_files: u64,
    pub freed_bytes: u64,
    pub kept_referenced_files: u64,
    pub failed_files: u64,
    pub trigger: String,
    pub last_run_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeletePreviewDto {
    pub requested_events: u64,
    pub found_events: u64,
    pub deletable_events: u64,
    pub skipped_in_progress_events: u64,
    pub photo_count: u64,
    pub photo_bytes: u64,
    pub video_count: u64,
    pub video_bytes: u64,
    pub kept_referenced_photos: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct DeleteSummaryDto {
    pub found_events: u64,
    pub deleted_events: u64,
    pub deleted_files: u64,
    pub failed_files: u64,
    pub kept_referenced_files: u64,
    pub skipped_in_progress_events: u64,
    pub removed_outbox_rows: u64,
    pub bytes_moved_to_recycle: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct EventCandidate {
    pub id: i64,
    pub ts_ms: i64,
    pub snapshot_path: Option<String>,
    pub video_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupScope {
    Manual { event_ids: Vec<i64> },
    AutoRules,
}

#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: i64,
}

#[derive(Debug, Clone)]
struct MediaItem {
    path: PathBuf,
    key: String,
    is_photo: bool,
    size: u64,
    mtime_ms: i64,
}

fn system_time_ms(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_millis().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_millis().min(i64::MAX as u128) as i64),
    }
}
fn mtime_ms_of(md: &fs::Metadata) -> Option<i64> { md.modified().ok().map(system_time_ms) }

#[cfg(windows)]
fn is_reparse(md: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & 0x0400 != 0
}
#[cfg(not(windows))]
fn is_reparse(_md: &fs::Metadata) -> bool { false }

/// 去掉 Windows verbatim `\\?\` 前缀（Shell API 兼容性）。
pub fn strip_verbatim_path(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.strip_prefix("UNC\\") {
            PathBuf::from(format!(r"\\{unc}"))
        } else {
            PathBuf::from(rest)
        }
    } else if let Some(rest) = s.strip_prefix("//?/") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

fn lexical_normalize(p: &Path) -> Option<PathBuf> {
    let p = strip_verbatim_path(p);
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => { if !out.pop() { return None; } }
            Component::Normal(s) => out.push(s),
        }
    }
    Some(out)
}

fn components_start_with_ci(base: &Path, target: &Path) -> bool {
    let mut bi = base.components();
    let mut ti = target.components();
    loop {
        match (bi.next(), ti.next()) {
            (None, _) => return true,
            (Some(_), None) => return false,
            (Some(b), Some(t)) => {
                if !b.as_os_str().to_string_lossy().eq_ignore_ascii_case(&t.as_os_str().to_string_lossy()) {
                    return false;
                }
            }
        }
    }
}

pub fn normalize_path_key(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_lowercase()
}
pub fn normalize_pb(p: &Path) -> String { normalize_path_key(&p.to_string_lossy()) }

fn is_forbidden_name(p: &Path) -> bool {
    if p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("recording")).unwrap_or(false) {
        return true;
    }
    if p.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case("templates.json")).unwrap_or(false) {
        return true;
    }
    // 显式拒绝 identity / var 目录段（即使调用方传入异常的 root 组合）
    let lowered: Vec<String> = p.components().map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase()).collect();
    if lowered.first().map(|s| s == "var").unwrap_or(false) { return true; }
    for pair in lowered.windows(2) {
        if pair[0] == "data" && (pair[1] == "identity" || pair[1] == "var") {
            return true;
        }
    }
    false
}

/// 仅允许 canonical（文件不存在时词法归一 + 最近已存在祖先 canonical）位于 captures_root 内的普通文件。
/// 拒绝 symlink / reparse 文件本身、`.recording`、`templates.json` 与 data/identity。
pub fn is_safe_capture_file(captures_root: &Path, p: &Path) -> bool {
    if p.as_os_str().is_empty() || is_forbidden_name(p) {
        return false;
    }
    let root_canon = match fs::canonicalize(captures_root) {
        Ok(c) => strip_verbatim_path(&c),
        Err(_) => return false,
    };
    let target = if p.is_absolute() { p.to_path_buf() } else { captures_root.join(p) };
    match fs::symlink_metadata(&target) {
        Ok(md) => {
            if md.file_type().is_symlink() || is_reparse(&md) || !md.is_file() {
                return false;
            }
            let canon = match fs::canonicalize(&target) {
                Ok(c) => strip_verbatim_path(&c),
                Err(_) => return false,
            };
            components_start_with_ci(&root_canon, &canon)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let Some(lex) = lexical_normalize(&target) else { return false };
            let Some(root_lex) = lexical_normalize(&root_canon) else { return false };
            if !components_start_with_ci(&root_lex, &lex) { return false; }
            // 最近已存在祖先不能是指向 captures 外的 symlink
            let mut anc = lex.parent();
            while let Some(a) = anc {
                if let Ok(c) = fs::canonicalize(a) {
                    return components_start_with_ci(&root_canon, &strip_verbatim_path(&c));
                }
                anc = a.parent();
            }
            false
        }
        Err(_) => false,
    }
}

pub fn load_identity_ref_paths(root: &Path, vision_db_path: &Path) -> Result<HashSet<String>, String> {
    let mut out = HashSet::new();
    match fs::metadata(vision_db_path) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(format!("无法确认人物样本库状态，已中止清理：{e}")),
    }
    let res = (|| -> Result<(), rusqlite::Error> {
        let conn = Connection::open_with_flags(vision_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::from_millis(2000))?;
        let mut stmt = conn.prepare(
            "SELECT best_face_path FROM clusters WHERE best_face_path IS NOT NULL \
             UNION ALL SELECT face_path FROM embeddings WHERE face_path IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            let s = row?;
            if !s.trim().is_empty() {
                if let Some(p) = resolve_abs_under_root(root, &s) {
                    out.insert(normalize_pb(&p));
                }
            }
        }
        Ok(())
    })();
    match res {
        Ok(()) => Ok(out),
        Err(e) => Err(format!("无法确认人物样本引用，已取消文件清理：{e}")),
    }
}


/// 所有外部来源路径的唯一解析入口：以数据根 `root` 为基准（与 AppState::safe_media 一致），
/// 纯词法消解 `.`/`..` 并去 verbatim 前缀；绝不基于进程 CWD 解析相对路径。
pub fn resolve_abs_under_root(root: &Path, raw: &str) -> Option<PathBuf> {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(|c| c == '\0') { return None; }
    let cleaned = strip_verbatim_path(Path::new(s));
    let joined = if cleaned.is_absolute() { cleaned } else { root.join(&cleaned) };
    let norm = lexical_normalize(&joined)?;
    if !norm.is_absolute() { return None; }
    Some(strip_verbatim_path(&norm))
}

/// 纯汇总：(existed_before, exists_after, bytes) -> (deleted_files, failed_files, bytes)。
/// 只有「处置前存在且处置后不存在」才计入删除数与字节；前态不存在不计入。
pub fn tally_disposal_entries(entries: &[(bool, bool, u64)]) -> (u64, u64, u64) {
    let mut deleted = 0u64;
    let mut failed = 0u64;
    let mut bytes = 0u64;
    for &(before, after, size) in entries {
        if before && !after {
            deleted += 1;
            bytes = bytes.saturating_add(size);
        } else if before && after {
            failed += 1;
        }
    }
    (deleted, failed, bytes)
}

pub fn is_recording_active(recording_path: &Path, now_ms: i64) -> bool {
    match fs::metadata(recording_path) {
        Ok(md) if md.is_file() => match mtime_ms_of(&md) {
            Some(m) => m > now_ms || now_ms.saturating_sub(m) < RECORDING_ACTIVE_MS,
            None => true,
        },
        _ => false,
    }
}

fn sidecar(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn non_empty_opt(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

fn derived_mp4_from_snap_abs(snap_abs: &Path) -> PathBuf { snap_abs.with_extension("mp4") }

fn event_snapshot_abs(root: &Path, ev: &EventCandidate) -> Option<PathBuf> {
    non_empty_opt(&ev.snapshot_path).and_then(|s| resolve_abs_under_root(root, s))
}

/// 事件录像绝对路径（已按 root 解析+词法归一）：video_path 非空优先；否则按 snapshot 同 stem 推导。
fn event_mp4_candidate(root: &Path, ev: &EventCandidate) -> Option<PathBuf> {
    if let Some(v) = non_empty_opt(&ev.video_path) {
        resolve_abs_under_root(root, v)
    } else {
        event_snapshot_abs(root, ev).map(|snap| derived_mp4_from_snap_abs(&snap))
    }
}

/// 纳入媒体候选的 mp4 绝对路径：video_path 非空用原值解析；为空时推导且文件存在才考虑。
fn event_mp4_media_candidate(root: &Path, ev: &EventCandidate) -> Option<PathBuf> {
    if let Some(v) = non_empty_opt(&ev.video_path) {
        resolve_abs_under_root(root, v)
    } else {
        let d = event_snapshot_abs(root, ev).map(|snap| derived_mp4_from_snap_abs(&snap))?;
        if d.is_file() { Some(d) } else { None }
    }
}

pub fn load_events_readonly(db: &Path) -> Result<Vec<EventCandidate>, String> {
    if !db.exists() {
        return Ok(Vec::new());
    }
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("只读打开事件库失败：{e}"))?;
    conn.busy_timeout(Duration::from_millis(2000)).map_err(e2s)?;
    let has_table: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='events'", [], |r| r.get(0),
    ).map_err(e2s)?;
    if has_table == 0 {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare("SELECT id, ts_ms, snapshot_path, video_path FROM events").map_err(e2s)?;
    let rows = stmt.query_map([], |r| Ok(EventCandidate {
        id: r.get(0)?,
        ts_ms: r.get(1)?,
        snapshot_path: r.get::<_, Option<String>>(2)?,
        video_path: r.get::<_, Option<String>>(3)?,
    })).map_err(e2s)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(e2s)?);
    }
    Ok(out)
}

/// 递归扫描 captures 下普通文件（不跟随 symlink/reparse 目录），返回大小与 mtime。
pub fn scan_regular_files(captures_root: &Path) -> Vec<ScannedFile> {
    let mut out = Vec::new();
    let mut stack = vec![captures_root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() { continue; }
            if ft.is_dir() {
                if let Ok(md) = fs::symlink_metadata(&path) {
                    if !is_reparse(&md) { stack.push(path); }
                }
            } else if ft.is_file() {
                if let Ok(md) = fs::symlink_metadata(&path) {
                    if is_reparse(&md) { continue; }
                    let size = md.len();
                    let mtime_ms = mtime_ms_of(&md).unwrap_or(0);
                    out.push(ScannedFile { path, size, mtime_ms });
                }
            }
        }
    }
    out
}

fn media_kind(p: &Path) -> Option<bool> {
    let ext = p.extension().and_then(|e| e.to_str())?;
    if ext.eq_ignore_ascii_case("jpg") { Some(true) } else if ext.eq_ignore_ascii_case("mp4") { Some(false) } else { None }
}

fn build_key_owners(root: &Path, events: &[EventCandidate]) -> HashMap<String, HashSet<i64>> {
    let mut m: HashMap<String, HashSet<i64>> = HashMap::new();
    for ev in events {
        if let Some(p) = event_snapshot_abs(root, ev) {
            m.entry(normalize_pb(&p)).or_default().insert(ev.id);
        }
        if let Some(mp4) = event_mp4_candidate(root, ev) {
            m.entry(normalize_pb(&mp4)).or_default().insert(ev.id);
        }
    }
    m
}

/// 跨进程清理锁：持久锁文件 `<root>/var/state/storage_cleanup.lock` 上的 OS 字节锁（LockFileEx）。
/// 锁文件永不删除，OS 在句柄关闭或进程退出时自动释放字节锁，无陈旧锁与删新锁竞态。
#[cfg(windows)]
pub struct CleanupLock {
    file: fs::File,
    overlapped: windows_sys::Win32::System::IO::OVERLAPPED,
    locked: bool,
}

#[cfg(windows)]
impl CleanupLock {
    pub fn acquire(root: &Path, now_ms: i64) -> Result<Option<Self>, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
        let dir = root.join("var").join("state");
        fs::create_dir_all(&dir).map_err(|e| format!("创建锁目录失败：{e}"))?;
        let path = dir.join("storage_cleanup.lock");
        let mut file = OpenOptions::new().read(true).write(true).create(true).open(&path)
            .map_err(|e| format!("打开清理锁文件失败：{e}"))?;
        let mut overlapped = windows_sys::Win32::System::IO::OVERLAPPED::default();
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0, 1, 0, &mut overlapped,
            )
        };
        if ok == 0 {
            return Ok(None);
        }
        // best-effort 写入诊断信息（不影响锁本身）
        let _ = file.set_len(0);
        let _ = file.seek(SeekFrom::Start(0));
        let _ = write!(file, "pid={} started_ms={}\n", std::process::id(), now_ms);
        Ok(Some(Self { file, overlapped, locked: true }))
    }
}
#[cfg(windows)]
impl Drop for CleanupLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
        if self.locked {
            unsafe {
                UnlockFileEx(
                    self.file.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE,
                    0, 1, 0, &mut self.overlapped,
                );
            }
            self.locked = false;
        }
        // 注意：绝不删除锁文件本体；File 随 struct 字段 Drop 关闭
    }
}

#[cfg(not(windows))]
static NONWIN_LOCAL_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> = std::sync::LazyLock::new(|| std::sync::Mutex::new(()));
#[cfg(not(windows))]
pub struct CleanupLock { _guard: Option<std::sync::MutexGuard<'static, ()>> }
#[cfg(not(windows))]
impl CleanupLock {
    pub fn acquire(_root: &Path, _now_ms: i64) -> Result<Option<Self>, String> {
        match NONWIN_LOCAL_LOCK.try_lock() {
            Ok(g) => Ok(Some(Self { _guard: Some(g) })),
            Err(_) => Ok(None),
        }
    }
}
#[cfg(not(windows))]
impl Drop for CleanupLock {
    fn drop(&mut self) { let _ = self._guard.take(); }
}

/// 容量规则纯选择：输入 `(timestamp_ms, bytes)`，返回最旧优先入选的原索引。
/// 仅当容量超 max_total_bytes 或空闲 < min_free_bytes 时触发；停止需同时满足目标容量与（触发时的）最低空闲要求。
pub fn select_oldest_for_capacity(
    candidates: &[(i64, u64)], total_bytes: u64, target_cap_bytes: u64, max_total_bytes: u64,
    free_bytes: Option<u64>, min_free_bytes: u64,
) -> Vec<usize> {
    let cap_hit = total_bytes > max_total_bytes;
    let free_hit = free_bytes.map(|f| f < min_free_bytes).unwrap_or(false);
    if !cap_hit && !free_hit { return Vec::new(); }
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    order.sort_by_key(|&i| (candidates[i].0, i));
    let mut freed = 0u64;
    let mut picked = Vec::new();
    for idx in order {
        picked.push(idx);
        freed = freed.saturating_add(candidates[idx].1);
        let remaining = total_bytes.saturating_sub(freed);
        let cap_ok = !cap_hit || remaining <= target_cap_bytes;
        let free_ok = !free_hit || free_bytes.unwrap_or(0).saturating_add(freed) >= min_free_bytes;
        if cap_ok && free_ok { break; }
    }
    picked
}

struct ManualPlan {
    found: u64,
    skipped_active: u64,
    to_delete_event_ids: Vec<i64>,
    photos: Vec<MediaItem>,
    videos: Vec<MediaItem>,
    kept_ref_photos: HashSet<String>,
    kept_ref_media: HashSet<String>,
}

fn make_media_item(path: PathBuf, is_photo: bool) -> MediaItem {
    debug_assert!(path.is_absolute(), "MediaItem.path 必须已解析为绝对路径: {}", path.display());
    let (size, mtime_ms) = fs::metadata(&path)
        .ok()
        .map(|m| (m.len(), mtime_ms_of(&m).unwrap_or(0)))
        .unwrap_or((0, 0));
    let key = normalize_pb(&path);
    MediaItem { path, key, is_photo, size, mtime_ms }
}

fn build_manual_plan(root: &Path, event_ids: &[i64], now_ms: i64) -> Result<ManualPlan, String> {
    let paths = DataPaths::new(root);
    let mut req_set: BTreeSet<i64> = BTreeSet::new();
    for &id in event_ids { if id > 0 { req_set.insert(id); } }
    if req_set.is_empty() {
        return Ok(ManualPlan { found: 0, skipped_active: 0, to_delete_event_ids: Vec::new(), photos: Vec::new(), videos: Vec::new(), kept_ref_photos: HashSet::new(), kept_ref_media: HashSet::new() });
    }
    let (cap_root, outbox_db) = crate::paths::configured_data_dirs(root);
    let all_events = load_events_readonly(&outbox_db)?;
    let refs = load_identity_ref_paths(root, &paths.vision_db())?;
    let owners = build_key_owners(root, &all_events);

    let mut found = 0u64;
    let mut skipped_active = 0u64;
    let mut to_delete = Vec::new();
    let mut skipped_ids = HashSet::new();
    let selected: Vec<&EventCandidate> = all_events.iter().filter(|ev| req_set.contains(&ev.id)).collect();
    for ev in &selected {
        found += 1;
        let active = event_mp4_candidate(root, ev)
            .map(|mp4| is_recording_active(&sidecar(&mp4, ".recording"), now_ms))
            .unwrap_or(false);
        if active {
            skipped_active += 1;
            skipped_ids.insert(ev.id);
        } else {
            to_delete.push(ev.id);
        }
    }
    let to_delete_set: HashSet<i64> = to_delete.iter().copied().collect();
    let _ = skipped_ids;
    let retained_ids: HashSet<i64> = all_events.iter().map(|ev| ev.id).filter(|id| !to_delete_set.contains(id)).collect();

    let mut photos_map: BTreeMap<String, MediaItem> = BTreeMap::new();
    let mut videos_map: BTreeMap<String, MediaItem> = BTreeMap::new();
    let mut kept_ref_photos = HashSet::new();
    let mut kept_ref_media = HashSet::new();
    for ev in selected {
        if skipped_ids.contains(&ev.id) { continue; }
        let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
        if let Some(p) = event_snapshot_abs(root, ev) { candidates.push((p, true)); }
        if let Some(v) = event_mp4_media_candidate(root, ev) { candidates.push((v, false)); }
        for (p, is_photo) in candidates {
            if !is_safe_capture_file(&cap_root, &p) { continue; }
            let item = make_media_item(p, is_photo);
            if refs.contains(&item.key) {
                kept_ref_media.insert(item.key.clone());
                if is_photo { kept_ref_photos.insert(item.key.clone()); }
                continue;
            }
            let shared_with_retained = owners.get(&item.key).map(|set| set.iter().any(|id| retained_ids.contains(id))).unwrap_or(false);
            if shared_with_retained { continue; }
            if is_photo { photos_map.entry(item.key.clone()).or_insert(item); }
            else { videos_map.entry(item.key.clone()).or_insert(item); }
        }
    }
    Ok(ManualPlan {
        found,
        skipped_active,
        to_delete_event_ids: to_delete,
        photos: photos_map.into_values().collect(),
        videos: videos_map.into_values().collect(),
        kept_ref_photos,
        kept_ref_media,
    })
}

pub fn preview_manual(root: &Path, event_ids: &[i64], now_ms: i64) -> Result<DeletePreviewDto, String> {
    if event_ids.len() > 50_000 { return Err("单次删除事件数不能超过 50000".into()); }
    if event_ids.is_empty() { return Ok(DeletePreviewDto::default()); }
    let p = build_manual_plan(root, event_ids, now_ms)?;
    Ok(DeletePreviewDto {
        requested_events: event_ids.iter().filter(|&&id| id > 0).collect::<HashSet<_>>().len() as u64,
        found_events: p.found,
        deletable_events: p.found.saturating_sub(p.skipped_active),
        skipped_in_progress_events: p.skipped_active,
        photo_count: p.photos.len() as u64,
        photo_bytes: p.photos.iter().map(|m| m.size).sum(),
        video_count: p.videos.len() as u64,
        video_bytes: p.videos.iter().map(|m| m.size).sum(),
        kept_referenced_photos: p.kept_ref_photos.len() as u64,
    })
}

fn delete_in_batches(tx: &Transaction<'_>, table: &str, column: &str, ids: &[i64]) -> Result<u64, String> {
    let mut total = 0u64;
    for chunk in ids.chunks(SQL_BATCH) {
        if chunk.is_empty() { continue; }
        let marks = std::iter::repeat("?").take(chunk.len()).collect::<Vec<_>>().join(",");
        let sql = format!("DELETE FROM {table} WHERE {column} IN ({marks})");
        let n = tx.execute(&sql, params_from_iter(chunk.iter())).map_err(e2s)?;
        total += n as u64;
    }
    Ok(total)
}

fn extract_payload_keys(root: &Path, payload: &str) -> Vec<String> {
    let mut keys = Vec::new();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) {
        for k in ["video_path", "snapshot_path"] {
            if let Some(p) = v.get(k).and_then(|x| x.as_str()).and_then(|s| resolve_abs_under_root(root, s)) {
                keys.push(normalize_pb(&p));
            }
        }
    }
    keys
}

fn remove_sidecars_best_effort(mp4: &Path, now_ms: i64) {
    let ready = sidecar(mp4, ".ready");
    if ready.is_file() { let _ = fs::remove_file(&ready); }
    let rec = sidecar(mp4, ".recording");
    if rec.exists() && !is_recording_active(&rec, now_ms) {
        // 陈旧（≥60s 或过去时间戳非未来）才清理；未来 mtime 已由 active 拦截
        let _ = fs::remove_file(&rec);
    }
}

struct DisposeOutcome {
    deleted_files: u64,
    failed_files: u64,
    bytes: u64,
}

fn dispose_files(
    items: &[MediaItem], now_ms: i64,
    disposer: &dyn Fn(&[PathBuf]) -> Vec<bool>,
    should_stop: &dyn Fn() -> bool,
) -> DisposeOutcome {
    let mut out = DisposeOutcome { deleted_files: 0, failed_files: 0, bytes: 0 };
    for chunk in items.chunks(DISPOSE_BATCH) {
        if should_stop() { break; }
        // 调用处置闭包前记录处置前状态（existed_before 与当时大小）
        let before: Vec<(bool, u64)> = chunk.iter().map(|item| {
            let existed = item.path.exists();
            let size = fs::metadata(&item.path).map(|m| m.len()).unwrap_or(item.size);
            (existed, size)
        }).collect();
        let paths: Vec<PathBuf> = chunk.iter().map(|m| m.path.clone()).collect();
        let _reported = disposer(&paths);
        let mut tally_in = Vec::with_capacity(chunk.len());
        for (i, item) in chunk.iter().enumerate() {
            let (existed_before, size_before) = before[i];
            let exists_after = item.path.exists();
            tally_in.push((existed_before, exists_after, size_before));
            if existed_before && !exists_after && !item.is_photo {
                remove_sidecars_best_effort(&item.path, now_ms);
            }
        }
        let (d, f, b) = tally_disposal_entries(&tally_in);
        out.deleted_files += d;
        out.failed_files += f;
        out.bytes = out.bytes.saturating_add(b);
    }
    out
}

pub fn execute_manual(
    root: &Path, event_ids: &[i64], delete_photos: bool, delete_videos: bool, now_ms: i64,
    disposer: &dyn Fn(&[PathBuf]) -> Vec<bool>, should_stop: &dyn Fn() -> bool,
) -> Result<DeleteSummaryDto, String> {
    if event_ids.len() > 50_000 { return Err("单次删除事件数不能超过 50000".into()); }
    let p = build_manual_plan(root, event_ids, now_ms)?;
    if p.found == 0 {
        return Ok(DeleteSummaryDto { found_events: 0, ..Default::default() });
    }
    let mut items: Vec<MediaItem> = Vec::new();
    if delete_photos { items.extend(p.photos.iter().cloned()); }
    if delete_videos { items.extend(p.videos.iter().cloned()); }
    items.sort_by(|a, b| a.key.cmp(&b.key));
    // 文件处置前预计算计划媒体 key 与命中的活跃独立通知 id；首事务一次取消，commit 后才动文件，无第二 DB 写事务。
    let db_path = crate::paths::configured_data_dirs(root).1;
    let planned_keys: HashSet<String> = items.iter().map(|i| i.key.clone()).collect();
    let null_outbox_ids = collect_planned_null_outbox_ids(root, &db_path, &planned_keys)?;
    let (deleted_events, removed_outbox_rows) =
        commit_db_tx_first(&db_path, &p.to_delete_event_ids, &null_outbox_ids)?;
    let disp = dispose_files(&items, now_ms, disposer, should_stop);
    let (deleted_files, failed_files, bytes_moved) = (disp.deleted_files, disp.failed_files, disp.bytes);
    let mut warnings = Vec::new();
    if p.skipped_active > 0 {
        warnings.push(format!("有 {} 个事件正在录像或录像收尾中，已整事件跳过", p.skipped_active));
    }
    if failed_files > 0 {
        warnings.push(format!("有 {failed_files} 个文件未能移入回收站，文件仍保留在磁盘上"));
    }
    if deleted_files > 0 {
        warnings.push("已删除文件进入 Windows 回收站；回收站清空前磁盘空间不会立即释放".into());
    }
    Ok(DeleteSummaryDto {
        found_events: p.found,
        deleted_events,
        deleted_files,
        failed_files,
        kept_referenced_files: p.kept_ref_media.len() as u64,
        skipped_in_progress_events: p.skipped_active,
        removed_outbox_rows,
        bytes_moved_to_recycle: bytes_moved,
        warnings,
    })
}

pub fn run_auto_cleanup(
    root: &Path, policy: &RetentionPolicy, trigger: &str, now_ms: i64,
    disposer: &dyn Fn(&[PathBuf]) -> Vec<bool>, should_stop: &dyn Fn() -> bool,
) -> Result<CleanupRunDto, String> {
    let _guard = match CleanupLock::acquire(root, now_ms)? {
        Some(g) => g,
        None => return Ok(CleanupRunDto {
            ran: false, skipped_reason: LOCK_BUSY_REASON.into(), trigger: trigger.to_string(), last_run_ms: now_ms, ..Default::default()
        }),
    };
    let paths = DataPaths::new(root);
    let (cap_root, outbox_db) = crate::paths::configured_data_dirs(root);
    let refs = load_identity_ref_paths(root, &paths.vision_db())?;
    let events = load_events_readonly(&outbox_db)?;
    let event_ts: HashMap<i64, i64> = events.iter().map(|e| (e.id, e.ts_ms)).collect();
    let active_events: HashSet<i64> = events.iter().filter(|ev| {
        event_mp4_candidate(root, ev).map(|mp4| is_recording_active(&sidecar(&mp4, ".recording"), now_ms)).unwrap_or(false)
    }).map(|ev| ev.id).collect();
    let owners = build_key_owners(root, &events);
    let protect_ms = (policy.protect_seconds.min(i64::MAX as u64 / 1000) * 1000) as i64;
    let day_ms = (policy.keep_days as i64).saturating_mul(86_400_000);
    let day_cutoff = now_ms.saturating_sub(day_ms);

    let mut kept_ref_keys = HashSet::new();
    // 身份引用的文件 key 集合（保守在 basic_ok 前先统计 key 命中即可，统计用途）
    for r in &refs {
        kept_ref_keys.insert(r.clone());
    }

    // 扫描文件索引：key -> ScannedFile（仅媒体扩展）
    let scanned = scan_regular_files(&cap_root);
    let total_bytes: u64 = scanned.iter().map(|f| f.size).sum();
    let mut media_by_key: HashMap<String, ScannedFile> = HashMap::new();
    for sf in &scanned {
        if media_kind(&sf.path).is_some() {
            if let Some(abs_p) = resolve_abs_under_root(root, &sf.path.to_string_lossy()) {
                let mut resolved = sf.clone();
                resolved.path = abs_p.clone();
                media_by_key.entry(normalize_pb(&abs_p)).or_insert(resolved);
            }
        }
    }

    let basic_file_ok = |path: &Path, mtime_ms: i64, key: &str| -> bool {
        if refs.contains(key) || !is_safe_capture_file(&cap_root, path) { return false; }
        let age_ok = mtime_ms <= now_ms && now_ms.saturating_sub(mtime_ms) >= protect_ms;
        age_ok
    };
    let active_rec_for_item = |path: &Path, is_photo: bool| -> bool {
        let mp4 = if is_photo { path.with_extension("mp4") } else { path.to_path_buf() };
        is_recording_active(&sidecar(&mp4, ".recording"), now_ms)
    };

    // 事件媒体候选
    let mut event_media: HashMap<i64, Vec<MediaItem>> = HashMap::new();
    for ev in &events {
        let mut list = Vec::new();
        if let Some(p) = event_snapshot_abs(root, ev) {
            if is_safe_capture_file(&cap_root, &p) {
                let item = make_media_item(p, true);
                if refs.contains(&item.key) { kept_ref_keys.insert(item.key.clone()); }
                list.push(item);
            }
        }
        if let Some(v) = event_mp4_media_candidate(root, ev) {
            if is_safe_capture_file(&cap_root, &v) {
                let item = make_media_item(v, false);
                if refs.contains(&item.key) { kept_ref_keys.insert(item.key.clone()); }
                list.push(item);
            }
        }
        event_media.insert(ev.id, list);
    }

    let mut pre_chosen: HashMap<String, MediaItem> = HashMap::new();
    let mut day_event_ids: BTreeSet<i64> = BTreeSet::new();
    for ev in &events {
        if ev.ts_ms < day_cutoff && !active_events.contains(&ev.id) {
            day_event_ids.insert(ev.id);
            for item in event_media.get(&ev.id).into_iter().flatten() {
                if !active_rec_for_item(&item.path, item.is_photo) {
                    pre_chosen.entry(item.key.clone()).or_insert_with(|| item.clone());
                }
            }
        }
    }
    // 孤儿媒体：不属于任何事件的 snapshot/video 推导 key
    for (key, sf) in &media_by_key {
        if owners.contains_key(key) { continue; }
        let Some(is_photo) = media_kind(&sf.path) else { continue };
        if sf.mtime_ms < day_cutoff && basic_file_ok(&sf.path, sf.mtime_ms, key) && !active_rec_for_item(&sf.path, is_photo) {
            pre_chosen.entry(key.clone()).or_insert_with(|| make_media_item(sf.path.clone(), is_photo));
        }
    }

    // 容量规则
    let gib = 1024f64 * 1024f64 * 1024f64;
    let max_total_bytes = (policy.max_total_gb * gib) as u64;
    let min_free_bytes = (policy.min_free_gb * gib) as u64;
    let free_probe = if cap_root.exists() { cap_root.as_path() } else { root };
    let free_bytes = disk_free_bytes(free_probe);
    let mut cap_event_ids: BTreeSet<i64> = BTreeSet::new();

    let mut cand_tuples: Vec<(i64, u64)> = Vec::new();
    let mut cand_groups: Vec<(Option<i64>, Vec<MediaItem>)> = Vec::new();
    for ev in &events {
        if day_event_ids.contains(&ev.id) || active_events.contains(&ev.id) { continue; }
        let files: Vec<MediaItem> = event_media.get(&ev.id).into_iter().flatten()
            .filter(|it| !pre_chosen.contains_key(&it.key))
            .filter(|it| basic_file_ok(&it.path, it.mtime_ms, &it.key) && !active_rec_for_item(&it.path, it.is_photo))
            .cloned().collect();
        let bytes: u64 = files.iter().map(|m| m.size).sum();
        if !files.is_empty() && bytes > 0 {
            cand_tuples.push((ev.ts_ms, bytes));
            cand_groups.push((Some(ev.id), files));
        }
    }
    for (key, sf) in &media_by_key {
        if owners.contains_key(key) || pre_chosen.contains_key(key) { continue; }
        let Some(is_photo) = media_kind(&sf.path) else { continue };
        if basic_file_ok(&sf.path, sf.mtime_ms, key) && !active_rec_for_item(&sf.path, is_photo) && sf.size > 0 {
            let item = make_media_item(sf.path.clone(), is_photo);
            cand_tuples.push((sf.mtime_ms, sf.size));
            cand_groups.push((None, vec![item]));
        }
    }
    let target_cap = (max_total_bytes as f64 * 0.98) as u64;
    let cap_indices = select_oldest_for_capacity(&cand_tuples, total_bytes, target_cap, max_total_bytes, free_bytes, min_free_bytes);
    for idx in cap_indices {
        let (eid, files) = &cand_groups[idx];
        if let Some(id) = eid { cap_event_ids.insert(*id); }
        for it in files { pre_chosen.entry(it.key.clone()).or_insert_with(|| it.clone()); }
    }

    let mut prospective_ids = day_event_ids.clone();
    prospective_ids.extend(cap_event_ids.iter().copied());

    // 最终文件过滤：所有引用它的事件都在本次删除集合、无身份引用、过保护期、无活跃录像
    let mut final_files: BTreeMap<String, MediaItem> = BTreeMap::new();
    for (key, item) in pre_chosen {
        if !basic_file_ok(&item.path, item.mtime_ms, &key) || active_rec_for_item(&item.path, item.is_photo) { continue; }
        if let Some(own) = owners.get(&key) {
            let all_selected = own.iter().all(|id| prospective_ids.contains(id));
            let all_old_enough = own.iter().all(|id| {
                event_ts.get(id).map(|ts| *ts <= now_ms && now_ms.saturating_sub(*ts) >= protect_ms).unwrap_or(false)
            });
            if !all_selected || !all_old_enough { continue; }
        }
        final_files.insert(key, item);
    }

    // 容量入选事件必须至少有 1 个文件真正入选才删事件行；天数规则事件行按天数删（排除活跃录像）。
    // trigger 为 "auto" 或 "manual_rules"（后台自动与 UI“立即按规则清理一次”）时：因 refs 身份引用保护而仍留盘的媒体，
    // 其事件行（及关联 outbox）一并保留，避免“图留行删”成隐形孤儿。
    // 按 ID 勾选显式删除走 execute_manual（不经 run_auto_cleanup），保持用户显式删行语义不变。
    let refs_keep_row = |id: &i64| -> bool {
        if !matches!(trigger, "auto" | "manual_rules") { return false; }
        event_media.get(id).into_iter().flatten().any(|it| refs.contains(&it.key) && it.path.is_file())
    };
    let mut final_event_ids: BTreeSet<i64> = day_event_ids
        .into_iter()
        .filter(|id| !active_events.contains(id) && !refs_keep_row(id))
        .collect();
    for id in cap_event_ids {
        if active_events.contains(&id) { continue; }
        let has_file = event_media.get(&id).into_iter().flatten().any(|it| final_files.contains_key(&it.key));
        if has_file { final_event_ids.insert(id); }
    }
    let final_ids_vec: Vec<i64> = final_event_ids.into_iter().collect();
    let final_files_vec: Vec<MediaItem> = final_files.into_values().collect();

    // 单一首事务取消关联与计划内独立待发通知 + 删 events 行 -> 事务外处置文件（无第二 DB 写事务）
    let db_path = outbox_db;
    let planned_keys: HashSet<String> = final_files_vec.iter().map(|i| i.key.clone()).collect();
    let null_outbox_ids = collect_planned_null_outbox_ids(root, &db_path, &planned_keys)?;
    let (deleted_events, _) = commit_db_tx_first(&db_path, &final_ids_vec, &null_outbox_ids)?;
    let disp = dispose_files(&final_files_vec, now_ms, disposer, should_stop);
    let (removed_files, failed_files, freed_bytes) = (disp.deleted_files, disp.failed_files, disp.bytes);
    // kept_referenced_files：本次捕获目录或事件中因 vision 引用保护而未删的文件去重数
    let kept_count = kept_ref_keys.iter().filter(|k| {
        media_by_key.contains_key(*k) || event_media.values().flatten().any(|m| &m.key == *k)
    }).count() as u64;

    let rec = CleanupRecord {
        last_run_ms: now_ms, trigger: trigger.to_string(), removed_events: deleted_events,
        removed_files, freed_bytes, kept_referenced_files: kept_count, failed_files,
    };
    if let Err(e) = write_last_cleanup(root, &rec) {
        eprintln!("room-watch retention: 写入清理记录失败：{e}");
    }
    Ok(CleanupRunDto {
        ran: true, skipped_reason: String::new(), removed_events: deleted_events, removed_files,
        freed_bytes, kept_referenced_files: kept_count, failed_files,
        trigger: trigger.to_string(), last_run_ms: now_ms,
    })
}

/// 纯函数：从活跃独立通知 (id, payload_json) 中挑出 video_path/snapshot_path 归一 key 命中计划集合的行 id。
fn planned_null_outbox_ids(root: &Path, rows: &[(i64, String)], planned_keys: &HashSet<String>) -> Vec<i64> {
    if planned_keys.is_empty() { return Vec::new(); }
    rows.iter()
        .filter(|(_, payload)| extract_payload_keys(root, payload).iter().any(|k| planned_keys.contains(k)))
        .map(|(id, _)| *id)
        .collect()
}

/// 事务外只读短查询活跃（pending）且 event_id IS NULL 的通知，解析 JSON 后返回待取消 id（不在事务内做全表 JSON 遍历）。
fn collect_planned_null_outbox_ids(root: &Path, db_path: &Path, planned_keys: &HashSet<String>) -> Result<Vec<i64>, String> {
    if planned_keys.is_empty() || !db_path.exists() { return Ok(Vec::new()); }
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(e2s)?;
    conn.busy_timeout(Duration::from_millis(5000)).map_err(e2s)?;
    let has_outbox: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='outbox'", [], |r| r.get(0),
    ).map_err(e2s)?;
    if has_outbox == 0 { return Ok(Vec::new()); }
    let rows: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT id, payload_json FROM outbox WHERE event_id IS NULL AND status IN ('pending')").map_err(e2s)?;
        let mapped = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).map_err(e2s)?;
        mapped.collect::<Result<Vec<_>, _>>().map_err(e2s)?
    };
    Ok(planned_null_outbox_ids(root, &rows, planned_keys))
}

fn commit_db_tx_first(db_path: &Path, event_ids: &[i64], null_outbox_ids: &[i64]) -> Result<(u64, u64), String> {
    if !db_path.exists() { return Ok((0, 0)); }
    let mut conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(e2s)?;
    conn.busy_timeout(Duration::from_millis(5000)).map_err(e2s)?;
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).map_err(e2s)?;
    // IMMEDIATE 直接拿写锁，避免只读快照升级写锁触发 BUSY_SNAPSHOT。
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(e2s)?;
    let has_outbox: i64 = tx.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='outbox'", [], |r| r.get(0)).map_err(e2s)?;
    let has_events: i64 = tx.query_row("SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='events'", [], |r| r.get(0)).map_err(e2s)?;
    let mut removed_outbox = 0u64;
    if has_outbox > 0 {
        removed_outbox += delete_in_batches(&tx, "outbox", "event_id", event_ids)?;
        for chunk in null_outbox_ids.chunks(SQL_BATCH) {
            if chunk.is_empty() { continue; }
            let marks = std::iter::repeat("?").take(chunk.len()).collect::<Vec<_>>().join(",");
            let sql = format!(
                "DELETE FROM outbox WHERE event_id IS NULL AND status IN ('pending') AND id IN ({marks})"
            );
            removed_outbox += tx.execute(&sql, params_from_iter(chunk.iter())).map_err(e2s)? as u64;
        }
    }
    let deleted_events = if has_events > 0 { delete_in_batches(&tx, "events", "id", event_ids)? } else { 0 };
    tx.commit().map_err(e2s)?;
    Ok((deleted_events, removed_outbox))
}

fn cleanup_json_path(root: &Path) -> PathBuf {
    root.join("var").join("state").join("storage_cleanup.json")
}

pub fn read_last_cleanup(root: &Path) -> Option<CleanupRecord> {
    let txt = fs::read_to_string(cleanup_json_path(root)).ok()?;
    serde_json::from_str::<CleanupRecord>(&txt).ok()
}

fn write_last_cleanup(root: &Path, rec: &CleanupRecord) -> Result<(), String> {
    let path = cleanup_json_path(root);
    if let Some(dir) = path.parent() { fs::create_dir_all(dir).map_err(e2s)?; }
    let body = serde_json::to_vec_pretty(rec).map_err(e2s)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, body).map_err(e2s)?;
    if fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&path);
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename cleanup json: {e}"));
        }
    }
    Ok(())
}

pub fn permanent_delete(paths: &[PathBuf]) -> Vec<bool> {
    paths.iter().map(|p| { let _ = fs::remove_file(p); !p.exists() }).collect()
}

/// 构造双 NUL 结尾 UTF-16 pFrom 多字符串（调用前需确保路径合法；内嵌 NUL 返回空 Vec）。
pub fn encode_pfrom(paths: &[PathBuf]) -> Vec<u16> {
    let mut out = Vec::new();
    for p in paths {
        let s = p.to_string_lossy();
        if s.chars().any(|c| c == '\0') { return Vec::new(); }
        out.extend(s.encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

pub fn shell_path_string(p: &Path) -> Option<String> {
    let stripped = strip_verbatim_path(p);
    let s = stripped.to_string_lossy().to_string();
    if s.is_empty() || s.chars().any(|c| c == '\0') { return None; }
    if s.encode_utf16().count() > 240 { return None; }
    Some(s)
}

/// 通过 Windows Shell 移入回收站并逐路径用 `!p.exists()` 实测确认。
/// 注意：若所在盘回收站被系统策略禁用，Windows Shell 会直接永久删除文件并返回成功（文件同样消失）。
#[cfg(windows)]
pub fn recycle_paths(paths: &[PathBuf]) -> Vec<bool> {
    use windows_sys::Win32::UI::Shell::{
        SHFileOperationW, SHFILEOPSTRUCTW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
    };
    let mut out = vec![false; paths.len()];
    for chunk_start in (0..paths.len()).step_by(DISPOSE_BATCH) {
        let chunk_end = (chunk_start + DISPOSE_BATCH).min(paths.len());
        let mut valid_idx: Vec<usize> = Vec::new();
        let mut clean_paths: Vec<PathBuf> = Vec::new();
        for i in chunk_start..chunk_end {
            let p = &paths[i];
            // 仅处理当前真实存在且路径长度合规的文件；不存在的不计成功
            if p.exists() {
                if let Some(s) = shell_path_string(p) {
                    valid_idx.push(i);
                    clean_paths.push(PathBuf::from(s));
                }
            }
        }
        if valid_idx.is_empty() { continue; }
        let wide = encode_pfrom(&clean_paths);
        if wide.len() < 2 { continue; }
        let flags = FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI;
        let mut op = SHFILEOPSTRUCTW {
            wFunc: FO_DELETE,
            pFrom: wide.as_ptr(),
            pTo: std::ptr::null(),
            fFlags: flags as u16,
            fAnyOperationsAborted: 0,
            ..Default::default()
        };
        unsafe { SHFileOperationW(&mut op); }
        for i in valid_idx {
            out[i] = !paths[i].exists();
        }
    }
    out
}

#[cfg(not(windows))]
pub fn recycle_paths(paths: &[PathBuf]) -> Vec<bool> { vec![false; paths.len()] }

#[cfg(windows)]
pub fn disk_free_bytes(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut probe = Some(path.to_path_buf());
    let target = loop {
        match probe {
            Some(p) if p.exists() => break p,
            Some(p) => probe = p.parent().map(|x| x.to_path_buf()),
            None => return None,
        }
    };
    let s = shell_path_string(&target)?;
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    let mut avail: u64 = 0;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, std::ptr::null_mut(), std::ptr::null_mut()) };
    if ok != 0 { Some(avail) } else { None }
}
#[cfg(not(windows))]
pub fn disk_free_bytes(_path: &Path) -> Option<u64> { None }


#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::DataPaths;
    use crate::store::Db;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn now() -> i64 { crate::now_ms() }

    struct Fixture { root: PathBuf }
    impl Fixture {
        fn new(tag: &str) -> Self {
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::SeqCst);
            let root = std::env::temp_dir().join(format!("rw-b3a-core-{}-{}-{}", std::process::id(), tag, n));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("data/captures")).unwrap();
            Self { root }
        }
        fn paths(&self) -> DataPaths { DataPaths::new(&self.root) }
        fn cap(&self, rel: &str) -> PathBuf { self.root.join("data/captures").join(rel) }
        fn write_file(&self, p: &Path, content: &[u8]) {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        fn set_age_ms(&self, p: &Path, age_ms: i64) {
            let t = SystemTime::now() - Duration::from_millis(age_ms.max(0) as u64);
            fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        }
        fn open_db(&self) -> Db { Db::open(&self.paths().outbox_db()).unwrap() }
        fn insert_event(&self, db: &Db, id: i64, ts: i64, snap: Option<&Path>, vid: Option<&Path>) {
            let s = snap.map(|p| p.to_string_lossy().to_string());
            let v = vid.map(|p| p.to_string_lossy().to_string());
            db.with_conn(|c| {
                c.execute("INSERT INTO events(id,ts_ms,kind,label,snapshot_path,video_path) VALUES(?1,?2,'stranger_enter','x',?3,?4)", rusqlite::params![id, ts, s, v]).unwrap();
                Ok(())
            }).unwrap();
        }
        fn add_outbox(&self, db: &Db, event_id: Option<i64>, payload: &str, status: &str) {
            db.with_conn(|c| {
                c.execute("INSERT INTO outbox(event_id,channel,payload_json,dedup_key,status,next_attempt_at,created_ms) VALUES(?1,'wecom_bot',?2,?3,?4,0,0)",
                    rusqlite::params![event_id, payload, format!("k{}", crate::now_ms()) + &format!("_{:?}", std::thread::current().id()) + &format!("_{}", unique_seq()), status]).unwrap();
                Ok(())
            }).unwrap();
        }
        fn create_vision(&self, refs: &[&Path]) {
            let vdb = self.paths().vision_db();
            fs::create_dir_all(vdb.parent().unwrap()).unwrap();
            let c = Connection::open(&vdb).unwrap();
            c.execute_batch("CREATE TABLE IF NOT EXISTS clusters(id INTEGER PRIMARY KEY, best_face_path TEXT); CREATE TABLE IF NOT EXISTS embeddings(id INTEGER PRIMARY KEY, face_path TEXT);").unwrap();
            for (i, p) in refs.iter().enumerate() {
                let s = p.to_string_lossy().to_string();
                c.execute("INSERT INTO clusters(id,best_face_path) VALUES(?1,?2)", rusqlite::params![i as i64 + 1, s]).unwrap();
            }
        }
        fn event_count(&self) -> i64 {
            self.open_db().with_conn(|c| { Ok(c.query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0)).unwrap()) }).unwrap()
        }
    }
    impl Drop for Fixture { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }
    fn unique_seq() -> usize { static S: AtomicUsize = AtomicUsize::new(0); S.fetch_add(1, Ordering::SeqCst) }

    fn real_disposer(batch: &[PathBuf]) -> Vec<bool> {
        batch.iter().map(|p| { let _ = fs::remove_file(p); !p.exists() }).collect()
    }

    #[test]
    fn auto_cleanup_refs_protected_keeps_event_row_and_outbox() {
        let f = Fixture::new("refs_row_keep");
        let n = now();
        let day = 86_400_000i64;
        let ref_jpg = f.cap("ref_keep.jpg");
        let plain_jpg = f.cap("plain_old.jpg");
        f.write_file(&ref_jpg, b"ref-jpg");
        f.set_age_ms(&ref_jpg, 40 * day);
        f.write_file(&plain_jpg, b"plain-jpg");
        f.set_age_ms(&plain_jpg, 40 * day);
        f.create_vision(&[]);
        // 用 embeddings.face_path 模拟聚类身份引用（而非 clusters.best_face_path）
        let vc = Connection::open(f.paths().vision_db()).unwrap();
        vc.execute("INSERT INTO embeddings(id, face_path) VALUES(99, ?1)", rusqlite::params![ref_jpg.to_string_lossy().to_string()]).unwrap();
        drop(vc);

        let db = f.open_db();
        f.insert_event(&db, 101, n - 40 * day, Some(&ref_jpg), None);
        f.insert_event(&db, 102, n - 40 * day, Some(&plain_jpg), None);
        f.add_outbox(&db, Some(101), r#"{"a":1}"#, "pending");
        f.add_outbox(&db, Some(102), r#"{"a":2}"#, "pending");

        let r = run_auto_cleanup(&f.root, &RetentionPolicy::default(), "auto", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_events, 1, "仅无引用超期事件删行");
        assert!(ref_jpg.exists(), "refs 身份引用照片必须保留在磁盘");
        assert!(!plain_jpg.exists(), "无引用超期照片应被删除");
        assert_eq!(f.event_count(), 1, "refs 保护图对应的事件行也必须保留，不能成隐形孤儿");
        let alive_ids: Vec<i64> = db.with_conn(|c| {
            let mut st = c.prepare("SELECT id FROM events ORDER BY id").unwrap();
            let rows = st.query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect();
            Ok(rows)
        }).unwrap();
        assert_eq!(alive_ids, vec![101]);
        let ob_kept: i64 = db.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM outbox WHERE event_id=101", [], |r| r.get(0)).unwrap())).unwrap();
        assert_eq!(ob_kept, 1, "保留事件关联的 outbox 不随本规则删除");

    }

    #[test]
    fn manual_rules_cleanup_refs_protected_keeps_event_row_and_outbox() {
        let f = Fixture::new("refs_manual_rules_keep");
        let n = now();
        let day = 86_400_000i64;
        let ref_jpg = f.cap("mr_ref_keep.jpg");
        let plain_jpg = f.cap("mr_plain_old.jpg");
        f.write_file(&ref_jpg, b"mr-ref-jpg");
        f.set_age_ms(&ref_jpg, 40 * day);
        f.write_file(&plain_jpg, b"mr-plain-jpg");
        f.set_age_ms(&plain_jpg, 40 * day);
        f.create_vision(&[]);
        let vc = Connection::open(f.paths().vision_db()).unwrap();
        vc.execute("INSERT INTO embeddings(id, face_path) VALUES(98, ?1)", rusqlite::params![ref_jpg.to_string_lossy().to_string()]).unwrap();
        drop(vc);

        let db = f.open_db();
        f.insert_event(&db, 101, n - 40 * day, Some(&ref_jpg), None);
        f.insert_event(&db, 102, n - 40 * day, Some(&plain_jpg), None);
        f.add_outbox(&db, Some(101), r#"{"src":"mr1"}"#, "pending");
        f.add_outbox(&db, Some(102), r#"{"src":"mr2"}"#, "pending");

        // UI“立即按规则清理一次”走 run_auto_cleanup(trigger="manual_rules")，必须与 auto 一样保护 refs 图对应的事件行
        let r = run_auto_cleanup(&f.root, &RetentionPolicy::default(), "manual_rules", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_events, 1, "manual_rules 仅物理删除无引用超期事件行，refs 保护行保留");
        assert!(ref_jpg.exists(), "refs 引用照片留盘");
        assert!(!plain_jpg.exists(), "无引用超期照片被物理清理");
        assert_eq!(f.event_count(), 1, "manual_rules 下 refs 保护事件行不得删成隐形孤儿");
        let alive_ids: Vec<i64> = db.with_conn(|c| {
            let mut st = c.prepare("SELECT id FROM events ORDER BY id").unwrap();
            let rows = st.query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect();
            Ok(rows)
        }).unwrap();
        assert_eq!(alive_ids, vec![101]);
        let ob101: i64 = db.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM outbox WHERE event_id=101", [], |r| r.get(0)).unwrap())).unwrap();
        assert_eq!(ob101, 1, "保留事件 101 的关联 outbox 不随 manual_rules 删除");
        let ob102: i64 = db.with_conn(|c| Ok(c.query_row("SELECT COUNT(*) FROM outbox WHERE event_id=102", [], |r| r.get(0)).unwrap())).unwrap();
        assert_eq!(ob102, 0, "被清理事件 102 的关联 outbox 随事务删除");

        // 按 ID 勾选显式删除 execute_manual 不受 refs_keep_row 影响：仍显式删行（引用图本身仍受 refs 保护留盘）
        let s = execute_manual(&f.root, &[101], true, true, n, &real_disposer, &|| false).unwrap();
        assert_eq!(s.deleted_events, 1, "execute_manual 显式按 ID 删除事件行语义不变");
        assert_eq!(f.event_count(), 0);
        assert!(ref_jpg.exists(), "显式删行也不删身份引用照片");
    }

    #[test]
    fn retention_uses_configured_snapshot_and_outbox_paths() {
        let f = Fixture::new("custom_ret_paths");
        let n = now();
        fs::write(f.root.join("config.yaml"), r#"snapshot:
  dir: custom_cap
outbox:
  database: custom_db/events.db
"#).unwrap();
        let cap_dir = f.root.join("custom_cap");
        fs::create_dir_all(&cap_dir).unwrap();
        let jpg = cap_dir.join("old_custom.jpg");
        f.write_file(&jpg, b"custom-old");
        f.set_age_ms(&jpg, 40 * 86_400_000);
        let custom_db = f.root.join("custom_db/events.db");
        let db = Db::open(&custom_db).unwrap();
        f.insert_event(&db, 55, n - 40 * 86_400_000, Some(&jpg), None);
        drop(db);

        let prev = preview_manual(&f.root, &[55], n).unwrap();
        assert_eq!(prev.found_events, 1, "手动预览必须读自定义 outbox 库");
        assert_eq!(prev.photo_count, 1, "手动预览必须在自定义抓拍目录内匹配图片");

        let r = run_auto_cleanup(&f.root, &RetentionPolicy::default(), "auto", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_events, 1, "自动清理必须删自定义库中的到期事件");
        assert!(!jpg.exists(), "自动清理必须删自定义目录中的到期图片");
        assert!(!f.paths().outbox_db().exists(), "不得误建/误用默认 outbox.db");
    }

    #[test]
    fn policy_defaults_and_clamps() {
        let mut cfg = AppConfig::default();
        let p = RetentionPolicy::from_app_config(&cfg);
        assert_eq!(p, RetentionPolicy::default());
        cfg.storage.auto_clean = false;
        cfg.storage.max_total_gb = -1.0;
        cfg.storage.min_free_gb = -2.0;
        cfg.storage.check_minutes = 0;
        cfg.storage.protect_seconds = 5;
        cfg.snapshot = Some(serde_yaml::from_str("keep_days: 0\n").unwrap());
        let p = RetentionPolicy::from_app_config(&cfg);
        assert!(!p.auto_clean);
        assert_eq!(p.keep_days, 1);
        assert_eq!(p.max_total_gb, 20.0);
        assert_eq!(p.min_free_gb, 3.0);
        assert_eq!(p.check_minutes, 1);
        assert_eq!(p.protect_seconds, 60);
        cfg.storage.min_free_gb = 0.0;
        cfg.storage.check_minutes = 99999;
        cfg.storage.max_total_gb = f64::NAN;
        cfg.snapshot = Some(serde_yaml::from_str("keep_days: 999\n").unwrap());
        let p = RetentionPolicy::from_app_config(&cfg);
        assert_eq!(p.min_free_gb, 0.0);
        assert_eq!(p.check_minutes, 1440);
        assert_eq!(p.max_total_gb, 20.0);
        assert_eq!(p.keep_days, 365);
    }

    #[test]
    fn path_whitelist_rejects_traversal_siblings_identity_and_symlinks() {
        let f = Fixture::new("safe");
        let cap_root = f.paths().captures_dir();
        let good = f.cap("2026-12-01/a.jpg");
        f.write_file(&good, b"jpg");
        assert!(is_safe_capture_file(&cap_root, &good));
        assert!(is_safe_capture_file(&cap_root, &cap_root.join("2026-12-01/nonexistent.jpg")), "不存在的 captures 内路径允许");
        assert!(is_safe_capture_file(&cap_root, Path::new("2026-12-01/a.jpg")));
        let sibling = f.root.join("data/captures_evil/a.jpg");
        f.write_file(&sibling, b"x");
        assert!(!is_safe_capture_file(&cap_root, &sibling), "字符串前缀兄弟目录不能算子目录");
        assert!(!is_safe_capture_file(&cap_root, &cap_root.join("../../outside.jpg")));
        assert!(!is_safe_capture_file(&cap_root, &cap_root.join("sub/../../evil.jpg")));
        assert!(!is_safe_capture_file(&cap_root, &f.root.join("data/identity/a.jpg")));
        assert!(!is_safe_capture_file(&cap_root, &f.cap("templates.json")));
        assert!(!is_safe_capture_file(&cap_root, &f.cap("a.mp4.recording")));
        assert!(!is_safe_capture_file(&cap_root, Path::new("var/db/outbox.db")));
        assert_eq!(normalize_path_key("C:\\Foo\\Bar.JPG\\"), "c:/foo/bar.jpg");
        let target_outside = f.root.join("outside_real.jpg");
        f.write_file(&target_outside, b"secret");
        let link = f.cap("link.jpg");
        #[cfg(windows)]
        {
            if std::os::windows::fs::symlink_file(&target_outside, &link).is_ok() {
                assert!(!is_safe_capture_file(&cap_root, &link), "symlink 文件拒绝");
            }
        }
    }

    #[test]
    fn identity_refs_missing_ok_corrupt_err() {
        let f = Fixture::new("vision");
        let vdb = f.paths().vision_db();
        assert_eq!(load_identity_ref_paths(&f.root, &vdb).unwrap().len(), 0);
        f.write_file(&vdb, b"this is definitely not a sqlite database at all, padding bytes...");
        assert!(load_identity_ref_paths(&f.root, &vdb).is_err());
        fs::remove_file(&vdb).unwrap();
        let sample = f.cap("sample.jpg");
        f.write_file(&sample, b"s");
        f.create_vision(&[&sample]);
        let refs = load_identity_ref_paths(&f.root, &vdb).unwrap();
        assert!(refs.contains(&normalize_pb(&sample)));
    }

    #[test]
    fn cleanup_lock_os_byte_lock_exclusion_drop_and_persistent_file() {
        let f = Fixture::new("lock");
        let n = now();
        let lock_path = f.paths().state_dir().join("storage_cleanup.lock");
        let g1 = CleanupLock::acquire(&f.root, n).unwrap().expect("first lock");
        assert!(CleanupLock::acquire(&f.root, n + 1000).unwrap().is_none(), "持锁期间第二次失败");
        drop(g1);
        assert!(lock_path.is_file(), "锁文件持久存在不删除");
        let g2 = CleanupLock::acquire(&f.root, n + 2000).unwrap().expect("drop 后可再获取");
        drop(g2);
        assert!(lock_path.is_file());
    }

    #[test]
    fn capacity_pure_selection_oldest_first_and_free_target() {
        // (ts, bytes): idx0 ts=300, idx1 ts=100, idx2 ts=200, idx3 ts=400
        let c = vec![(300, 100), (100, 100), (200, 100), (400, 100)];
        let picked = select_oldest_for_capacity(&c, 400, 200, 350, None, 0);
        assert_eq!(picked, vec![1, 2], "最旧优先直到 <= target_cap");
        assert!(select_oldest_for_capacity(&c, 400, 200, 500, None, 0).is_empty(), "未超上限不触发");
        // free 100, min_free 250 -> 需再释放 150 才能 >=250
        let picked_free = select_oldest_for_capacity(&c, 400, 350, 1000, Some(100), 250);
        assert_eq!(picked_free, vec![1, 2]);
        // 全部为 0 字节候选时不死循环且不会虚假满足条件
        let zero = vec![(1, 0), (2, 0)];
        assert_eq!(select_oldest_for_capacity(&zero, 400, 200, 100, None, 0), vec![0, 1]);
    }

    #[test]
    fn manual_safety_sharing_flags_outbox_identity_and_active_recording() {
        let f = Fixture::new("manual");
        let n = now();
        let shared = f.cap("shared.jpg");
        let a1 = f.cap("a1.jpg");
        let v1 = f.cap("v1_only.mp4");
        let refjpg = f.cap("ref.jpg");
        let e4jpg = f.cap("e4.jpg");
        let e4mp4 = f.cap("e4.mp4");
        let outside = f.root.join("outside.jpg");
        for p in [&shared, &a1, &v1, &refjpg, &e4jpg, &e4mp4, &outside] { f.write_file(p, b"12345"); }
        fs::write(format!("{}.recording", e4mp4.display()), b"").unwrap();
        f.create_vision(&[&refjpg]);
        let db = f.open_db();
        f.insert_event(&db, 1, n - 100_000, Some(&shared), Some(&v1));
        f.insert_event(&db, 2, n - 200_000, Some(&shared), None);
        f.insert_event(&db, 3, n - 300_000, Some(&refjpg), None);
        f.insert_event(&db, 4, n - 400_000, Some(&e4jpg), Some(&e4mp4));
        f.insert_event(&db, 5, n - 500_000, Some(&outside), None);
        f.insert_event(&db, 6, n - 600_000, Some(&a1), None);
        f.add_outbox(&db, Some(1), "{\"snapshot_path\":\"x\"}", "pending");
        f.add_outbox(&db, None, &format!("{{\"video_path\":\"{}\"}}", v1.to_string_lossy().replace('\\', "\\\\")), "pending");
        f.add_outbox(&db, None, &format!("{{\"snapshot_path\":\"{}\"}}", a1.to_string_lossy().replace('\\', "\\\\")), "pending");
        f.add_outbox(&db, None, &format!("{{\"snapshot_path\":\"{}\"}}", shared.to_string_lossy().replace('\\', "\\\\")), "delivered");

        // e1 与 e6 共享? a1 仅 e6 引用; e1 与 e2 共享 shared.jpg；删 e1 时 shared 保留
        let prev1 = preview_manual(&f.root, &[1, 1, -3], n).unwrap();
        assert_eq!(prev1.requested_events, 1);
        assert_eq!(prev1.found_events, 1);
        assert_eq!(prev1.deletable_events, 1);
        assert_eq!(prev1.photo_count, 0, "shared.jpg 仍被未删 e2 引用 -> 不随删");
        assert_eq!(prev1.video_count, 1, "v1.mp4 未被 e2 引用 -> 可删");
        let prev_both = preview_manual(&f.root, &[1, 2], n).unwrap();
        assert_eq!(prev_both.photo_count, 1, "e1+e2 同删时 shared.jpg 可删");

        let prev4 = preview_manual(&f.root, &[4], n).unwrap();
        assert_eq!(prev4.skipped_in_progress_events, 1);
        assert_eq!(prev4.deletable_events, 0);
        assert_eq!(prev4.photo_count, 0);

        // 只删 e1，且 delete_videos=false -> v1.mp4 保留，且引用它的 pending 独立通知也保留
        let seen: std::cell::RefCell<Vec<PathBuf>> = std::cell::RefCell::new(Vec::new());
        let disp = |batch: &[PathBuf]| -> Vec<bool> {
            seen.borrow_mut().extend(batch.iter().cloned());
            real_disposer(batch)
        };
        let s = execute_manual(&f.root, &[1], true, false, n, &disp, &|| false).unwrap();
        assert_eq!(s.found_events, 1);
        assert_eq!(s.deleted_events, 1);
        assert_eq!(s.deleted_files, 0, "唯一候选 jpg 被共享保护且无其它 jpg");
        assert!(shared.exists() && v1.exists());
        assert!(!seen.borrow().iter().any(|p| normalize_pb(p) == normalize_pb(&shared)));
        db.with_conn(|c| {
            let c1: i64 = c.query_row("SELECT COUNT(*) FROM events WHERE id=1", [], |r| r.get(0)).unwrap();
            assert_eq!(c1, 0);
            let linked: i64 = c.query_row("SELECT COUNT(*) FROM outbox WHERE event_id=1", [], |r| r.get(0)).unwrap();
            assert_eq!(linked, 0, "event_id 关联 outbox 行删除");
            let null_rows: i64 = c.query_row("SELECT COUNT(*) FROM outbox WHERE event_id IS NULL", [], |r| r.get(0)).unwrap();
            assert_eq!(null_rows, 3, "视频保留 -> 其 pending 通知保留；delivered 不动");
            Ok(())
        }).unwrap();

        // 删除引用保护照片 e3 -> 文件保留，事件行删
        let s3 = execute_manual(&f.root, &[3], true, true, n, &disp, &|| false).unwrap();
        assert_eq!(s3.deleted_events, 1);
        assert_eq!(s3.deleted_files, 0);
        assert!(s3.kept_referenced_files >= 1);
        assert!(refjpg.exists());

        // 活跃录像 e4 整事件跳过
        let s4 = execute_manual(&f.root, &[4], true, true, n, &disp, &|| false).unwrap();
        assert_eq!(s4.skipped_in_progress_events, 1);
        assert_eq!(s4.deleted_events, 0);
        assert!(e4jpg.exists() && e4mp4.exists());
        assert_eq!(f.event_count(), 4, "剩余 e2,e4,e5,e6");

        // 越界 outside.jpg 绝不删，但 e5 事件行按选中删除
        let s5 = execute_manual(&f.root, &[5], true, true, n, &disp, &|| false).unwrap();
        assert_eq!(s5.deleted_events, 1);
        assert!(outside.exists(), "captures 外文件绝不删除");
    }

    #[test]
    fn shared_jpg_kept_for_manual_and_auto_when_other_event_retained() {
        let f = Fixture::new("shared2");
        let n = now();
        let jpg = f.cap("both.jpg");
        f.write_file(&jpg, b"12345");
        f.set_age_ms(&jpg, 40 * 86_400_000);
        let db = f.open_db();
        f.insert_event(&db, 10, n - 40 * 86_400_000, Some(&jpg), None);
        f.insert_event(&db, 11, n - 1000, Some(&jpg), None);
        // 自动规则：e10 过期但共享给近期 e11 -> jpg 保留，e10 事件行删
        let policy = RetentionPolicy::default();
        let r = run_auto_cleanup(&f.root, &policy, "manual_rules", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_events, 1);
        assert!(jpg.exists(), "另一事件仍保留时共享 jpg 不删");
        assert!(r.kept_referenced_files == 0);
        // 手动删 e11 -> e10 行已删，无其它事件引用 jpg -> 可删（即便 jpg 被引用? 不在 vision 引用中）
        let s = execute_manual(&f.root, &[11], true, true, n, &real_disposer, &|| false).unwrap();
        assert_eq!(s.deleted_files, 1);
        assert!(!jpg.exists());
    }

    #[test]
    fn corrupt_vision_db_aborts_both_manual_and_auto_without_deleting_anything() {
        let f = Fixture::new("corrupt");
        let n = now();
        let jpg = f.cap("old.jpg");
        f.write_file(&jpg, b"data");
        f.set_age_ms(&jpg, 40 * 86_400_000);
        let db = f.open_db();
        f.insert_event(&db, 1, n - 40 * 86_400_000, Some(&jpg), None);
        let vdb = f.paths().vision_db();
        fs::create_dir_all(vdb.parent().unwrap()).unwrap();
        fs::write(&vdb, b"NOT A SQLITE DATABASE FILE - CORRUPT").unwrap();
        let err = execute_manual(&f.root, &[1], true, true, n, &real_disposer, &|| false).unwrap_err();
        assert!(err.contains("无法确认人物样本引用"), "错误说明：{err}");
        assert!(jpg.exists());
        let err2 = run_auto_cleanup(&f.root, &RetentionPolicy::default(), "manual_rules", n, &real_disposer, &|| false);
        assert!(err2.is_err());
        assert!(jpg.exists());
        assert_eq!(f.event_count(), 1, "vision 引用无法确认时连 DB 行也不删");
    }

    #[test]
    fn auto_protect_counts_and_sidecars_exact() {
        let f = Fixture::new("auto2");
        let n = now();
        let day = 86_400_000i64;
        let j1 = f.cap("e1.jpg"); let m1 = f.cap("e1.mp4");
        for p in [&j1, &m1] { f.write_file(p, b"123456"); f.set_age_ms(p, 40 * day); }
        let fresh_m_jpg = f.cap("fresh_mtime.jpg");
        f.write_file(&fresh_m_jpg, b"abc");
        let recent_jpg = f.cap("recent.jpg");
        f.write_file(&recent_jpg, b"abc"); f.set_age_ms(&recent_jpg, 60_000);
        let orphan_old = f.cap("orphan/old.jpg");
        f.write_file(&orphan_old, b"xyz12"); f.set_age_ms(&orphan_old, 40 * day);
        let orphan_ref = f.cap("orphan/ref.jpg");
        f.write_file(&orphan_ref, b"xyz12"); f.set_age_ms(&orphan_ref, 40 * day);
        f.create_vision(&[&orphan_ref]);
        let stale_jpg = f.cap("stale/s.jpg"); let stale_mp4 = f.cap("stale/s.mp4");
        for p in [&stale_jpg, &stale_mp4] { f.write_file(p, b"1234"); f.set_age_ms(p, 40 * day); }
        let stale_rec = PathBuf::from(format!("{}.recording", stale_mp4.display()));
        f.write_file(&stale_rec, b""); f.set_age_ms(&stale_rec, 120_000);
        let ready_sidecar = PathBuf::from(format!("{}.ready", m1.display()));
        f.write_file(&ready_sidecar, b"");
        // protect_seconds 设为 600 -> recent_jpg (60s) 与 fresh_m_jpg (0s) 都受保护
        let db = f.open_db();
        f.insert_event(&db, 1, n - 40 * day, Some(&j1), Some(&m1));
        f.insert_event(&db, 2, n - 40 * day, Some(&fresh_m_jpg), None);
        f.insert_event(&db, 3, n - 60_000, Some(&recent_jpg), None);
        f.insert_event(&db, 4, n - 40 * day, Some(&stale_jpg), Some(&stale_mp4));
        let mut policy = RetentionPolicy::default();
        policy.protect_seconds = 600;
        let r = run_auto_cleanup(&f.root, &policy, "manual_rules", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_events, 3, "e1,e2,e4 天数删行；e3 近期保留");
        assert_eq!(r.removed_files, 5, "j1,m1,orphan_old,stale_jpg,stale_mp4");
        assert_eq!(r.freed_bytes, 6 + 6 + 5 + 4 + 4);
        assert_eq!(r.failed_files, 0);
        assert!(!j1.exists() && !m1.exists() && !orphan_old.exists() && !stale_jpg.exists() && !stale_mp4.exists());
        assert!(fresh_m_jpg.exists() && recent_jpg.exists() && orphan_ref.exists());
        assert!(!ready_sidecar.exists(), "mp4 删除后 .ready 清理");
        assert!(!stale_rec.exists(), "陈旧 recording 在 mp4 移除后清理");
        assert!(r.kept_referenced_files >= 1, "orphan_ref 被身份引用保留计数");
        let rec = read_last_cleanup(&f.root).expect("写入 last cleanup json");
        assert_eq!(rec.trigger, "manual_rules");
        assert_eq!(rec.removed_files, 5);
        let raw = fs::read_to_string(f.paths().state_dir().join("storage_cleanup.json")).unwrap();
        assert!(raw.contains("\"lastRunMs\"") && raw.contains("\"removedEvents\""));

        // 手动 delete_events 不改 lastCleanup
        execute_manual(&f.root, &[3], true, true, n, &real_disposer, &|| false).unwrap();
        assert_eq!(read_last_cleanup(&f.root).unwrap().trigger, "manual_rules");
    }

    #[test]
    fn manual_ignores_protect_seconds_but_auto_respects_it() {
        let f = Fixture::new("protect_cmp");
        let n = now();
        let jpg = f.cap("just_now.jpg");
        f.write_file(&jpg, b"123");
        let db = f.open_db();
        f.insert_event(&db, 1, n - 10_000, Some(&jpg), None);
        // auto 默认 protect 300s -> 不删
        let r = run_auto_cleanup(&f.root, &RetentionPolicy::default(), "auto", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_files, 0);
        assert!(jpg.exists());
        // 手动立即删 -> 不受 protect_seconds 阻拦
        let s = execute_manual(&f.root, &[1], true, true, n, &real_disposer, &|| false).unwrap();
        assert_eq!(s.deleted_files, 1);
        assert!(!jpg.exists());
    }

    #[test]
    fn capacity_rule_does_not_delete_rows_when_all_files_protected() {
        let f = Fixture::new("cap_zero");
        let n = now();
        let refjpg = f.cap("protected.jpg");
        f.write_file(&refjpg, &vec![7u8; 4096]);
        f.set_age_ms(&refjpg, 40 * 86_400_000);
        f.create_vision(&[&refjpg]);
        let db = f.open_db();
        f.insert_event(&db, 1, n - 40 * 86_400_000, Some(&refjpg), None);
        let mut policy = RetentionPolicy::default();
        policy.max_total_gb = 0.000001; // ~1048 bytes < 4096 -> 触发容量规则
        policy.keep_days = 365; // 天数规则不命中
        let r = run_auto_cleanup(&f.root, &policy, "manual_rules", n, &real_disposer, &|| false).unwrap();
        assert_eq!(r.removed_files, 0);
        assert_eq!(r.removed_events, 0, "容量模式不删 0 字节释放的事件行");
        assert!(refjpg.exists());
        assert_eq!(f.event_count(), 1);
    }

    #[test]
    fn should_stop_halts_between_file_batches() {
        let f = Fixture::new("cancel");
        let n = now();
        let db = f.open_db();
        for i in 0..120i64 {
            let p = f.cap(&format!("f{i:03}.jpg"));
            f.write_file(&p, b"1234");
            f.insert_event(&db, 1000 + i, n - 10_000, Some(&p), None);
        }
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls2 = calls.clone();
        let disp = move |batch: &[PathBuf]| -> Vec<bool> {
            calls2.fetch_add(1, Ordering::SeqCst);
            real_disposer(batch)
        };
        let stop_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop2 = stop_calls.clone();
        let stop = move || -> bool { stop2.fetch_add(1, Ordering::SeqCst) >= 1 };
        let s = execute_manual(&f.root, &(1000..1120).collect::<Vec<i64>>(), true, true, n, &disp, &stop).unwrap();
        assert_eq!(s.deleted_events, 120, "DB 事务先提交");
        assert_eq!(s.deleted_files, 100, "只执行第一批 100 个后停止");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(s.failed_files, 0);
    }

    #[test]
    fn pfrom_wide_double_nul_and_verbatim_strip() {
        assert_eq!(shell_path_string(Path::new(r"\\?\C:\foo\bar.jpg")).as_deref(), Some("C:\\foo\\bar.jpg"));
        assert_eq!(shell_path_string(Path::new("C:\\foo\\bar.jpg")).as_deref(), Some("C:\\foo\\bar.jpg"));
        assert!(shell_path_string(Path::new("C:\\bad\0name.jpg")).is_none());
        assert!(shell_path_string(Path::new(&format!("C:\\{}", "a".repeat(250)))).is_none());
        let paths = vec![PathBuf::from("C:\\a.jpg"), PathBuf::from("C:\\b 中.jpg")];
        let w = encode_pfrom(&paths);
        assert_eq!(w.len(), "C:\\a.jpg".encode_utf16().count() + 1 + "C:\\b 中.jpg".encode_utf16().count() + 2);
        assert_eq!(&w[w.len() - 2..], &[0, 0]);
        let inner: Vec<u16> = w[..w.len() - 1].to_vec();
        let s = String::from_utf16(&inner).unwrap();
        assert_eq!(s, "C:\\a.jpg\0C:\\b 中.jpg\0");
    }

    #[test]
    #[cfg(windows)]
    fn recycle_paths_temp_file_consistency() {
        let base = PathBuf::from("D:/Rust/tmp");
        fs::create_dir_all(&base).unwrap();
        let dir = base.join(format!("b3a_recycle_{}_{}", std::process::id(), unique_seq()));
        fs::create_dir_all(&dir).unwrap();
        let f1 = dir.join("one.jpg");
        fs::write(&f1, b"tiny").unwrap();
        let res = recycle_paths(std::slice::from_ref(&f1));
        assert_eq!(res.len(), 1);
        assert_eq!(res[0], !f1.exists(), "返回 bool 与文件是否存在一致");
        if f1.exists() { let _ = fs::remove_file(&f1); }
        let _ = fs::remove_dir(&dir);
        // 多文件批量路径映射一致性（用不存在的路径不会产生 panic）
        let missing = vec![dir.join("never_existed_a.jpg"), dir.join("never_existed_b.jpg")];
        let r2 = recycle_paths(&missing);
        assert_eq!(r2.len(), 2);
        assert_eq!(r2, vec![false, false]);
    }

    #[test]
    fn unix_now_epoch_sane() { assert!(UNIX_EPOCH.elapsed().unwrap().as_millis() > 0 && now() > 0); }

    #[test]
    fn fix1a_relative_db_snapshot_protected_by_absolute_vision_ref() {
        let f = Fixture::new("fix1a");
        let n = now();
        let abs_jpg = f.cap("rel_sample.jpg");
        f.write_file(&abs_jpg, b"sample");
        f.create_vision(&[&abs_jpg]); // vision.db 绝对路径
        let db = f.open_db();
        // DB 存 root 相对 legacy 路径
        f.insert_event(&db, 1, n - 10_000, Some(Path::new("data/captures/rel_sample.jpg")), None);
        let prev = preview_manual(&f.root, &[1], n).unwrap();
        assert_eq!(prev.kept_referenced_photos, 1, "相对 snapshot 解析后应命中绝对 vision 引用");
        assert_eq!(prev.photo_count, 0);
        let s = execute_manual(&f.root, &[1], true, true, n, &real_disposer, &|| false).unwrap();
        assert!(s.kept_referenced_files >= 1);
        assert!(abs_jpg.exists(), "身份引用照片保留");
    }

    #[test]
    fn fix1b_vision_relative_alias_in_embeddings_protected_and_keys_equal() {
        let f = Fixture::new("fix1bvis");
        let n = now();
        let jpg = f.cap("alias_ref.jpg");
        f.write_file(&jpg, b"face");
        f.create_vision(&[]);
        let vdb = f.paths().vision_db();
        let c = Connection::open(&vdb).unwrap();
        // embeddings.face_path 存带 ./ 和 sub/.. 的相对别名
        c.execute("INSERT INTO embeddings(id, face_path) VALUES(1, './data/captures/./sub/../alias_ref.jpg')", []).unwrap();
        drop(c);
        let db = f.open_db();
        f.insert_event(&db, 1, n - 10_000, Some(&jpg), None);
        let prev = preview_manual(&f.root, &[1], n).unwrap();
        assert_eq!(prev.kept_referenced_photos, 1, "embeddings 相对别名解析后与绝对 key 一致");
        let p1 = resolve_abs_under_root(&f.root, "./data/captures/./sub/../alias_ref.jpg").unwrap();
        let p2 = resolve_abs_under_root(&f.root, &jpg.to_string_lossy()).unwrap();
        assert_eq!(p1, p2);
        assert_eq!(normalize_pb(&p1), normalize_pb(&p2));
    }

    #[test]
    fn fix1b_shared_file_with_relative_alias_owner_kept_by_auto() {
        let f = Fixture::new("fix1shared");
        let n = now();
        let day = 86_400_000i64;
        let jpg = f.cap("shared_alias.jpg");
        f.write_file(&jpg, b"shared123");
        f.set_age_ms(&jpg, 40 * day);
        let db = f.open_db();
        // e1 老事件存绝对路径；e2 近期保留事件存 ./data/.../sub/.. 别名
        f.insert_event(&db, 1, n - 40 * day, Some(&jpg), None);
        f.insert_event(&db, 2, n - 60_000, Some(Path::new("./data/captures/./sub/../shared_alias.jpg")), None);
        let r = run_auto_cleanup(&f.root, &RetentionPolicy::default(), "auto", n, &real_disposer, &|| false).unwrap();
        assert!(jpg.exists(), "另一保留事件用相对别名引用同一文件，绝不能当孤儿/无共享删掉");
        assert_eq!(r.removed_files, 0);
        assert_eq!(f.event_count(), 1, "e1 行可删，e2 行保留");
    }

    #[test]
    fn fix1c_media_item_paths_absolute_and_decoy_never_touched() {
        let f = Fixture::new("fix1decoy");
        let n = now();
        let in_cap = f.cap("c_rel.jpg");
        f.write_file(&in_cap, b"inside");
        let decoy_name = format!("b3a_decoy_{}_{}.jpg", std::process::id(), unique_seq());
        let decoy_outside_root = std::env::temp_dir().join(&decoy_name);
        f.write_file(&decoy_outside_root, b"decoy-secret-bytes");
        let decoy_at_root = f.root.join("decoy_root_only.jpg");
        f.write_file(&decoy_at_root, b"root-decoy-bytes");

        let db = f.open_db();
        f.insert_event(&db, 1, n - 10_000, Some(Path::new("./data/captures/c_rel.jpg")), None);
        f.insert_event(&db, 2, n - 10_000, Some(Path::new("../")), None); // 目录也绝不删
        // 用相对 decoy 文件名（父目录逃逸）与纯文件名测试
        let decoy_rel_escape = format!("../{decoy_name}");
        f.insert_event(&db, 3, n - 10_000, Some(Path::new(&decoy_rel_escape)), None);
        f.insert_event(&db, 4, n - 10_000, Some(Path::new("decoy_root_only.jpg")), None);

        let plan = build_manual_plan(&f.root, &[1, 2, 3, 4], n).unwrap();
        assert!(!plan.photos.is_empty(), "captures 内相对候选应进入计划");
        assert!(plan.photos.iter().all(|m| m.path.is_absolute()), "MediaItem.path 必须全是绝对路径，实际 {:?}", plan.photos.iter().map(|m| &m.path).collect::<Vec<_>>());
        for m in &plan.photos {
            assert!(m.path.starts_with(&f.paths().captures_dir()), "每个 MediaItem 都在 captures 下");
        }
        execute_manual(&f.root, &[1, 2, 3, 4], true, true, n, &real_disposer, &|| false).unwrap();
        assert_eq!(fs::read(&decoy_outside_root).unwrap(), b"decoy-secret-bytes", "root 外/CWD 侧 decoy 字节不变");
        assert_eq!(fs::read(&decoy_at_root).unwrap(), b"root-decoy-bytes");
        assert!(!in_cap.exists(), "captures 内未保护的相对路径候选已按解析后的绝对路径删除");
        let _ = fs::remove_file(&decoy_outside_root);
    }

    #[test]
    fn fix1_resolve_abs_under_root_pure_rules() {
        let f = Fixture::new("resolve_pure");
        let got = resolve_abs_under_root(&f.root, "  data/captures/./x/../a.jpg  ").unwrap();
        assert_eq!(got, f.root.join("data/captures/a.jpg"));
        assert!(got.is_absolute());
        assert_eq!(resolve_abs_under_root(&f.root, ""), None);
        assert_eq!(resolve_abs_under_root(&f.root, "   "), None);
        // 纯文件名相对 root，而不是进程 CWD
        assert_eq!(resolve_abs_under_root(&f.root, "decoy.jpg").unwrap(), f.root.join("decoy.jpg"));
        // 逃逸到 root 上方但仍为绝对路径（交由白名单拒绝）
        let esc = resolve_abs_under_root(&f.root, "../outside_decoy.jpg").unwrap();
        assert!(esc.is_absolute());
        assert_eq!(esc, f.root.parent().unwrap().join("outside_decoy.jpg"));
        #[cfg(windows)]
        {
            assert_eq!(resolve_abs_under_root(&f.root, r"\\?\C:/foo/bar.jpg").unwrap(), PathBuf::from(r"C:/foo/bar.jpg"));
        }
    }

    #[test]
    fn planned_outbox_cancelled_before_disposal_even_if_disposer_fails() {
        let f = Fixture::new("fix1outbox");
        let n = now();
        let j1 = f.cap("e1.jpg"); let v1 = f.cap("e1.mp4");
        let v2 = f.cap("keep_other.mp4");
        for p in [&j1, &v1, &v2] { f.write_file(p, b"123456"); }
        let db = f.open_db();
        f.insert_event(&db, 1, n - 10_000, Some(&j1), Some(&v1));
        f.insert_event(&db, 2, n - 10_000, Some(&j1), Some(&v2));
        let payload_v1 = format!("{{\"video_path\":\"{}\"}}", v1.to_string_lossy().replace('\\', "\\\\"));
        let payload_v2 = format!("{{\"video_path\":\"{}\"}}", v2.to_string_lossy().replace('\\', "\\\\"));
        f.add_outbox(&db, None, &payload_v1, "pending");
        f.add_outbox(&db, None, &payload_v2, "pending");

        // 新语义：列入本次删除计划即随事件在首事务取消通知，即使 disposer 失败保留文件也不补发。
        let v1_for_concurrent = v1.clone();
        let fail_disp = |batch: &[PathBuf]| -> Vec<bool> {
            let c = rusqlite::Connection::open(f.paths().outbox_db()).unwrap();
            let remaining_null: i64 = c.query_row(
                "SELECT COUNT(*) FROM outbox WHERE event_id IS NULL AND status='pending'", [], |r| r.get(0),
            ).unwrap();
            assert_eq!(remaining_null, 1, "进入文件处置前计划内 v1 通知已取消，仅剩未删文件的 v2 通知");
            // 处置期间并发入队的新通知不被事后第二段 DB 写事务误删。
            let concurrent = format!("{{\"video_path\":\"{}\"}}", v1_for_concurrent.to_string_lossy().replace('\\', "\\\\"));
            c.execute(
                "INSERT INTO outbox(event_id,channel,payload_json,dedup_key,status,next_attempt_at,created_ms) VALUES(NULL,'wecom_bot',?1,'concurrent-during-dispose','pending',0,0)",
                rusqlite::params![concurrent],
            ).unwrap();
            vec![false; batch.len()]
        };
        let s = execute_manual(&f.root, &[1], true, true, n, &fail_disp, &|| false).unwrap();
        assert_eq!(s.deleted_events, 1);
        assert_eq!(s.deleted_files, 0);
        assert!(v1.exists());
        assert_eq!(s.removed_outbox_rows, 1, "首事务一次性取消 v1 计划通知");
        let (cnt_v1, cnt_v2, concurrent_rows) = db.with_conn(|c| {
            let mut stmt = c.prepare("SELECT payload_json FROM outbox WHERE event_id IS NULL AND (dedup_key IS NULL OR dedup_key <> 'concurrent-during-dispose')").unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            let mut p1 = 0; let mut p2 = 0;
            for r in rows {
                let s = r.unwrap();
                if s.contains("e1.mp4") { p1 += 1; }
                if s.contains("keep_other.mp4") { p2 += 1; }
            }
            let cc: i64 = c.query_row("SELECT COUNT(*) FROM outbox WHERE dedup_key='concurrent-during-dispose'", [], |r| r.get(0)).unwrap();
            Ok((p1, p2, cc))
        }).unwrap();
        assert_eq!((cnt_v1, cnt_v2), (0, 1), "原计划 v1 通知已取消，未删文件 v2 通知保留");
        assert_eq!(concurrent_rows, 1, "不存在处置后的第二 DB 写事务");
    }

    #[test]
    fn planned_null_outbox_ids_pure_matches_normalized_keys_only() {
        let root = PathBuf::from("D:/captures-root");
        let target = resolve_abs_under_root(&root, "data/captures/a.mp4").unwrap();
        let other = resolve_abs_under_root(&root, "data/captures/b.mp4").unwrap();
        let mut planned = HashSet::new();
        planned.insert(normalize_pb(&target));
        let rows = vec![
            (1, serde_json::json!({"video_path": target.to_string_lossy()}).to_string()),
            (2, serde_json::json!({"snapshot_path": target.to_string_lossy()}).to_string()),
            (3, serde_json::json!({"video_path": other.to_string_lossy()}).to_string()),
            (4, "not-json".to_string()),
            (5, "{}".to_string()),
        ];
        assert_eq!(planned_null_outbox_ids(&root, &rows, &planned), vec![1, 2]);
        assert!(planned_null_outbox_ids(&root, &rows, &HashSet::new()).is_empty());
    }

    #[test]
    fn fix1_orphan_outbox_success_and_keep_other_exact() {
        let f = Fixture::new("fix1outbox2");
        let n = now();
        let v_a = f.cap("a.mp4"); let v_b = f.cap("b.mp4");
        f.write_file(&v_a, b"aaaa"); f.write_file(&v_b, b"bbbb");
        let db = f.open_db();
        f.insert_event(&db, 1, n - 10_000, None, Some(&v_a));
        f.insert_event(&db, 2, n - 10_000, None, Some(&v_b));
        f.add_outbox(&db, None, &format!("{{\"video_path\":\"{}\"}}", v_a.to_string_lossy().replace('\\', "\\\\")), "pending");
        f.add_outbox(&db, None, &format!("{{\"video_path\":\"{}\"}}", v_b.to_string_lossy().replace('\\', "\\\\")), "pending");
        f.add_outbox(&db, Some(1), "{\"text\":\"linked\"}", "pending");
        // 只删 a.mp4（b 事件保留）成功处置 -> a 孤儿通知删、b 保留
        // 手动删 e1 但不删 jpg 不影响 mp4：delete_photos=false, delete_videos=true
        let s = execute_manual(&f.root, &[1], false, true, n, &real_disposer, &|| false).unwrap();
        assert_eq!(s.deleted_files, 1);
        assert_eq!(s.removed_outbox_rows, 2, "1 行孤儿 a 通知 + e1 关联行(此处无关联行时按实际核对)");
        let remain: Vec<String> = db.with_conn(|c| {
            let mut stmt = c.prepare("SELECT payload_json FROM outbox WHERE event_id IS NULL").unwrap();
            let r = stmt.query_map([], |x| x.get(0)).unwrap();
            Ok(r.map(|x| x.unwrap()).collect())
        }).unwrap();
        assert_eq!(remain.len(), 1);
        assert!(remain[0].contains("b.mp4"));
    }

    #[test]
    fn fix1_lock_persistent_two_handles_and_4_thread_peak_one() {
        use std::sync::Barrier;
        let f = Fixture::new("fix1lock");
        let n = now();
        let lock_file = f.paths().state_dir().join("storage_cleanup.lock");
        let g1 = CleanupLock::acquire(&f.root, n).unwrap().expect("g1");
        assert!(CleanupLock::acquire(&f.root, n).unwrap().is_none(), "独立句柄第二次获取返回占用");
        drop(g1);
        assert!(lock_file.is_file(), "持久锁文件 Drop 后仍存在");
        fs::write(&lock_file, b"arbitrary non-timestamp content").unwrap();
        let g2 = CleanupLock::acquire(&f.root, n).unwrap().expect("内容不影响 OS 字节锁获取");
        drop(g2);
        assert!(lock_file.is_file());

        let barrier = Arc::new(Barrier::new(4));
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let total = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..4).map(|_| {
            let root = f.root.clone();
            let b = barrier.clone(); let inf = in_flight.clone(); let pk = peak.clone(); let tot = total.clone();
            std::thread::spawn(move || {
                b.wait();
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                while std::time::Instant::now() < deadline {
                    if let Some(g) = CleanupLock::acquire(&root, n).unwrap() {
                        let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                        pk.fetch_max(cur, Ordering::SeqCst);
                        tot.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(15));
                        inf.fetch_sub(1, Ordering::SeqCst);
                        drop(g);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(3));
                }
            })
        }).collect();
        for h in handles { h.join().unwrap(); }
        assert_eq!(peak.load(Ordering::SeqCst), 1, "4 线程争抢最大同时持锁数必须 ==1");
        assert_eq!(total.load(Ordering::SeqCst), 4);
        assert!(lock_file.is_file());
    }

    #[test]
    fn fix1_dispose_counts_only_existed_before_and_gone_after() {
        // 纯汇总函数：前态不存在不计 deleted；前态在但处置后仍在算 failed
        assert_eq!(tally_disposal_entries(&[(false, false, 100), (true, false, 50), (true, true, 20)]), (1, 1, 50));
        // 行为层：disposer 谎报 true 但文件仍在磁盘 -> 不计 deleted_files
        let f = Fixture::new("fix1tally");
        let n = now();
        let jpg = f.cap("still_here.jpg");
        f.write_file(&jpg, b"12345");
        let db = f.open_db();
        f.insert_event(&db, 1, n - 10_000, Some(&jpg), None);
        let liar_disp = |batch: &[PathBuf]| -> Vec<bool> { vec![true; batch.len()] };
        let s = execute_manual(&f.root, &[1], true, true, n, &liar_disp, &|| false).unwrap();
        assert_eq!(s.deleted_files, 0, "文件仍存在就不算成功移走");
        assert_eq!(s.bytes_moved_to_recycle, 0);
        assert_eq!(s.failed_files, 1);
        assert!(jpg.exists());
    }

    #[test]
    fn fix1_identity_metadata_non_notfound_error_aborts() {
        let f = Fixture::new("fix1meta");
        // 含 NUL 的路径 metadata 返回 InvalidInput（非 NotFound）-> 必须 Err 而非当库不存在
        let bad = PathBuf::from("vision_bad\0name.db");
        let r = load_identity_ref_paths(&f.root, &bad);
        assert!(r.is_err(), "非 NotFound 的 metadata 错误不能当成库不存在");
        assert!(r.unwrap_err().contains("无法确认人物样本库状态"));
        let missing = f.root.join("var/db/vision.db");
        assert_eq!(load_identity_ref_paths(&f.root, &missing).unwrap().len(), 0);
    }

}
